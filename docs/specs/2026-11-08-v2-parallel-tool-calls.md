# v2 parallel tool calls within a turn: `parallel_safe`, `parallel_tools` and `KUBECLAW_TURN_TOOL_CONCURRENCY`

Status: approved (auto-develop; design coherence review passed in round 2 after seven round-1 revisions R1-R7 and three
round-2 clarifications R1a, R2a, R3a). Cycle A of the November scenario-gap work (`docs/scenario-gaps.md`, scenario 3 "Web
search with subagents", the "(medium) Tool calls in a turn run sequentially" item). Date 2026-11-08. Base: `v2` @ `0dae5d6b`.
This is the authoritative spec; it states the reconciled decisions only (later revisions are folded in, section 17 lists
code facts that differed from the design and how they were resolved).

## 1. Problem

A model may emit several `tool_use` blocks in one reply (the validator and the stored history already accept this), but the
coordinator runs them one after another. In `run_turn_body` (`crates/coordinator/src/turn/mod.rs`, the "Step 9" comment and the
`for (idx, (id, name, arguments)) in tool_calls.iter().enumerate()` loop) each call goes through `call_and_guard_tool` (admit,
dispatch, `on_tool_result` guard), is recorded, normalised by `rich::normalize_tool_content` and persisted before the next call
starts. Scenario 3 (a search fan-out: five independent lookups, each a multi-second foreground Job or MCP call) therefore costs
the sum of the calls instead of the longest one.

The platform has never promised otherwise, but it is self-contradictory about it: the M2a spec section 5 line 118 says
"sequential within a turn, parallel when the model emits parallel tool calls"; the `JobRunner::run` doc comment
(`crates/coordinator/src/jobs/mod.rs`, line ~235) and the `job_name` doc comment (`jobs/k8s.rs`, line ~562) say a model's
parallel batch is run concurrently by `join_all`, which nothing does; the tool-approval spec 4.2 and INSTALL.md (line ~2054)
say the calls of one turn run one after another.

Running every batch concurrently is not safe. Several pieces of state assume order:
- built-ins have read-after-write semantics (schedules, tasks, services, link codes, `read_attachment` media caps), and
  `TurnRichState` (the only `&mut` shared across calls) is used by `read_attachment` and `discard_tool_media`;
- `ApprovalRegistry` (`turn/approval.rs`) allows one pending entry per `(instance, conversation_ref)`: a concurrent second
  register is a `Collision`, which becomes `PromptFailed` and poisons the tool for the rest of the turn;
- `GuardAuthz` (`turn/hooks.rs`) memoises check-then-set across an `.await`, which is not atomic;
- a background tool returns at once (no win) and its task creation order is what `join_tasks`/`list_tasks` show.

So concurrency must be opted into, by the party who can vouch for it, and bounded.

## 2. Goals and non-goals

Goals:
- A tool the operator vouches for runs concurrently with the other such tools of the same reply: `parallel_safe` on a registry
  tool manifest, `parallel_tools` on a capability manifest.
- A per-turn bound, `KUBECLAW_TURN_TOOL_CONCURRENCY` (default 4, `1..=8`; 1 reproduces today's behaviour exactly).
- Results persisted, recorded and shown to the model in call order, whatever order the calls finish in.
- Everything not opted in stays a barrier: it runs alone, in its place in call order.
- Cancellation, the turn deadline and infrastructure errors keep their semantics; history never has an unanswered `tool_use`.
- Reference vehicles (fake-llm multi-call directive, capability-echo `sleep` tools), docs and tests at all three levels.

Non-goals (recorded in section 15):
- Parallel built-ins (D4) and MCP `readOnlyHint` (D1): no scenario needs them.
- Overlapping `on_tool_call` guard latency with admission of the same call (it overlaps execution of earlier calls only).
- A coordinator-wide cap on foreground Jobs (the bound is per turn).
- The workload gateway `/mcp` path (one call per request, no batch).
- Partial-result streaming to the user.
- Reordering calls (no DAG scheduling).

## 3. Decisions

| # | Decision |
|---|---|
| D1 | The operator opts a tool in, in the admin-registered manifest, like `requires_approval` and `approval_tools`. MCP `readOnlyHint` and any tool-self-declared flag are untrusted remote data and are not parsed. |
| D2 | Registry tool flag: `parallel_safe: boolean`, default false. Migration column `tool_manifest.parallel_safe BOOLEAN NOT NULL DEFAULT false`. |
| D3 | Capability flag: `parallel_tools`, an array of `"*"` or raw tool names (max 64), same shape and validation as `approval_tools`. Migration column `capability_manifest.parallel_tools JSONB NOT NULL DEFAULT '[]'`. |
| D4 | Built-ins are never eligible; they always run as barriers. |
| D5 | A call is eligible only if opted in, not approval-gated by any source, not a background tool, bound by no egress-gate refusal, and visible this turn (section 6). Everything else is a barrier. |
| D6 | The batch is partitioned in call order into segments: each maximal run of consecutive eligible calls is a parallel segment; each non-eligible call is a serial segment of one. Calls are never reordered. |
| D7 | Inside a segment: `stream::iter(calls).then(admit).map(execute).buffered(n)`, in the turn body, never `tokio::spawn` (section 7.2). Admission is serial in call order and pipelined with execution; execution is concurrent; post-processing is serial in call order. |
| D8 | `n` is `KUBECLAW_TURN_TOOL_CONCURRENCY`, per turn: default 4, range `1..=8`, strict parse, startup error otherwise. |
| D9 | One code path serves serial and parallel segments: admit, then execute, then post. `call_and_guard_tool` is split into `admit` and `execute`; the old function disappears. |
| D10 | `execute` takes no `&mut` turn state. `TurnRichState` is touched only in the serial post phase (and by built-ins, which are serial segments). |
| D11 | Notices from `on_tool_result` guards are written to the trail as each `execute` completes, tagged with the position `(batch sequence, call index)`; `NoticeBuffer` keeps the lowest position per (hook, capability) (9.2). |
| D12 | `GuardAuthz` becomes an atomic per-capability `tokio::sync::OnceCell` memo using `get_or_try_init`; an infrastructure `Err` is not cached. It serves the admit side, the result side and the reply-plan site. |
| D13 | An infrastructure `Err` (quota DB, policy query, result-guard error) or a persist failure ends the turn as today: the stream is dropped (cancelling in-flight siblings), synthetic results are persisted for every id without a row, the `Err` is returned. |
| D14 | Synthetic texts: the call that raised the error and every call that never started get `TOOL_CALL_FAILED_MESSAGE`; every sibling that was dispatched gets the new `TOOL_CALL_BATCH_INTERRUPTED_MESSAGE` (section 8.2). |
| D15 | Cancel and the turn deadline are unchanged: the body drop drops every in-flight call; `reconcile_unanswered_tool_uses` closes the history from the database. |
| D16 | Per-call budgets (`group_size`, `max_response_bytes`, the nested-call budget) are unchanged. `group_size` is already the batch size. |
| D17 | `duration_ms` keeps today's meaning: from the start of the call's own admission (quota, guards, any approval wait) to the end of its result guard. The instant is taken when `admit_call` starts for that call and carried in `Prepared`, so time spent queued behind earlier calls' admission, the `buffered(n)` limit or the ordered post phase is never counted. A refused call reports its admit time. |
| D18 | `attach_task` stays inside dispatch (R1). A parallel tool whose results start tasks creates them in completion order; `tool_result` rows stay in call order. |
| D19 | Admin PUT warnings, not errors (section 11); the runtime rule (D5) is the enforcement. A `parallel_tools` typo is a WARN at listing time, not a PUT warning. |
| D20 | Observability: nothing new but one `tracing` debug line per parallel segment of two or more calls (size, concurrency). No new audit, metric or label. |
| D21 | fake-llm gains `CALL_TOOLS:<json array>`; capability-echo gains `sleep` and `sleep_serial` (section 12). |
| D22 | Migration `0064_parallel_tool_calls.sql` (section 10). |

## 4. Declaring parallel safety

A tool or capability author never sets these; the operator does when registering. Opting in is the operator's statement that
concurrent calls of that tool, for the same user and conversation, are safe and have no ordering dependency on one another or
on the calls around them. A retry is a separate call (it is never merged).

### 4.1 Registry tools

`manifest-tool.schema.json` (`crates/proto/schemas/`, `additionalProperties: false`) gains

```json
"parallel_safe": { "type": "boolean", "description": "Calls to this tool may run concurrently with other opted-in calls of the same model reply (up to KUBECLAW_TURN_TOOL_CONCURRENCY per turn). Ignored for a tool that is background or approval-gated. Default false." }
```

`ToolManifest` (`crates/store/src/registry.rs`) gains `#[serde(default)] pub parallel_safe: bool`, always serialized (like
`requires_approval`, so GET returns an explicit `false`). `ToolManifestRow` (`crates/coordinator/src/jobs/mod.rs`) gains
`#[serde(default)] pub parallel_safe: bool`. The writer `put_tool` binds the new column (19 columns in the INSERT, and
`parallel_safe = EXCLUDED.parallel_safe` in the update list).

### 4.2 The 16-tuple limit

Both tool readers are at sqlx's 16-tuple limit: `load_all_tool_manifests` (`crates/coordinator/src/turn/tools.rs`, type
`ToolManifestSqlRow`) and the store's `ToolRow` / `TOOL_COLUMNS` (`registry.rs`, read by `get_tool` and `list_tools`). Adding a
column would make 17. The new value is folded, as `background` and `run_as` already are. The two boolean gates are folded
together: the `requires_approval` position becomes one value

```sql
jsonb_build_object('requires_approval', requires_approval, 'parallel_safe', parallel_safe)::text   -- coordinator reader
jsonb_build_object('requires_approval', requires_approval, 'parallel_safe', parallel_safe)         -- store reader (jsonb)
```

and a small helper reads the pair (`tool_gates_from_db(tool, value) -> (bool, bool)`, one copy in `kubeclaw_store::registry`,
the coordinator reader calls it on the parsed text). A value that is not an object, or a member that is not a boolean, reads
`requires_approval = true` (fail closed: gated) and `parallel_safe = false` with a WARN naming the tool; the SQL builds the
object from `NOT NULL` columns, so this is a hand-edit guard only. The tuple stays at 16 in both readers.

### 4.3 Capability tools

`manifest-capability.schema.json` gains `parallel_tools`, identical in shape to `approval_tools` (array, `maxItems: 64`,
`uniqueItems`, items `^(\*|[A-Za-z0-9_-]{1,64})$`). An item is `"*"` (every model-visible tool of the capability) or one raw,
unqualified tool name, exact and case-sensitive. Hooks (`kubeclaw/…`, `kubeclaw.…`) cannot be listed (the pattern refuses `/`
and `.`) and `"*"` never covers them.

`CapabilityManifest` gains `#[serde(default)] pub parallel_tools: Vec<String>` (always serialized). The predicate
`parallel_list_allows(items: &[String], raw: &str) -> bool` (`"*"` or an exact item) sits next to `approval_list_gates` in
`registry.rs`. `kubeclaw_store::capability::CapabilityRow` (`crates/store/src/capability.rs`) gains `parallel_tools: Vec<String>`
and a method `parallel_allowed(&self, raw_tool: &str) -> bool` beside `approval_gated`. The tolerant reader
`parallel_tools_from_db(capability, value)` mirrors `approval_tools_from_db` (a non-array is empty, a non-string member is
skipped, each with a WARN). The capability put's change-detection tuple (`IS DISTINCT FROM (...)` in `put_capability`) and the
INSERT/UPDATE gain the column, so a changed `parallel_tools` counts as a manifest change exactly as a changed `approval_tools`
does (health reset, G6c SD12).

Name clash to avoid: `registry.rs` also has a private tuple alias named `CapabilityRow`; the new column goes into that tuple
(12 to 13 members) and into `CAPABILITY_COLUMNS`, and `capability.rs`'s `CapabilitySqlRow` (8 to 9 members).

## 5. Configuration

`KUBECLAW_TURN_TOOL_CONCURRENCY`: unset = 4; otherwise ASCII digits only (no sign, no whitespace, no non-UTF-8) within `1..=8`;
anything else is a startup error naming the variable. It is read once at startup and applies per turn: up to `n` calls of one
turn in flight at once, while turns of different users and conversations still run concurrently.

- `crates/coordinator/src/config.rs`: `pub const DEFAULT_TURN_TOOL_CONCURRENCY: usize = 4;` and
  `pub fn parse_turn_tool_concurrency(raw: Option<&OsStr>) -> anyhow::Result<usize>`, a wrapper over `parse_bounded_seconds`
  (its parameters are `u64` and its name says seconds, but it is the repo's strict digits-only parser; `parse_oidc_clock_skew`
  already reuses it for a non-time quantity) with default 4, min 1, max 8, var `KUBECLAW_TURN_TOOL_CONCURRENCY`.
  `CoordinatorConfig` gains `pub turn_tool_concurrency: usize`, set in `from_env`, and the test `Default`-like literal near
  `approval_timeout: Duration::from_secs(120)` gains it.
- `crates/coordinator/src/turn/control.rs`: `TurnControl` gains a `tool_concurrency: usize` field (default 4),
  `with_tool_concurrency(mut self, n: usize) -> Self` (stores `n.clamp(1, MAX_TURN_TOOL_CONCURRENCY)`, a `pub const` = 8) and
  `tool_concurrency(&self) -> usize`, in the style of `with_approval_timeout`/`approval_timeout`.
- `crates/coordinator/src/bin/kubeclaw-coordinator.rs`: the `TurnControl::new(config.turn_max).with_approval_timeout(...)` chain
  gains `.with_tool_concurrency(config.turn_tool_concurrency)`.
- The turn reads `deps.turn_control.tool_concurrency()` (as `approval_gate` reads `approval_timeout()`).
- `docs/INSTALL.md` environment table gets the row (section 13); `crates/coordinator/tests/docs_env_reference.rs` fails the build
  of the docs if the variable is read in source and has no row.
- `config.rs` is `@full` in `e2e/gate/affected.map`: a change here runs the whole gate.

## 6. Eligibility

`VisibleTool::parallel_eligible(&self, egress: &EgressGate) -> bool` (`turn/tools.rs`; `EgressGate` is
`crate::egress::EgressGate { Unbound, Bound { profile, requires_approval }, ImageMismatch { profile } }`). A call is eligible
when ALL of these hold:

1. The tool name is in this turn's `visible` list. A model-invented or unknown name is a barrier, and it still yields today's
   `unknown tool <name>` result from `admit_tool_call`. The inert `TASK_RESULT_TOOL` marker is not visible, so a barrier too.
2. The source is not `ToolSource::Builtin`.
3. For `ToolSource::Registry(manifest)`: `manifest.parallel_safe`, and `manifest.background_deadline_seconds.is_none()`, and
   `!manifest.requires_approval`, and the egress gate is `Unbound` or `Bound { requires_approval: false, .. }`. `ImageMismatch`
   (and so any refusal) is a barrier.
4. For `ToolSource::Capability { capability, raw_tool_name }`: `capability.parallel_allowed(raw_tool_name)` and
   `!capability.approval_gated(raw_tool_name)` (gated wins when both lists match).
5. No approval gate can fire: equivalently `!approval::gated_with(&tool.source, profile_requires_approval)`, with
   `profile_requires_approval` taken from the `Bound` variant. Conditions 3 and 4 already imply it; `admit` still has the approval
   branch, and for a call in a parallel segment `debug_assert!`s that it is not taken.

The egress gate is resolved twice per registry call, once to partition and once inside `admit` (it is a pure lookup of static
operator profiles, `deps.jobs.egress_gate(manifest)`), so the two cannot disagree.

## 7. Batch scheduling

Replaces the Step 9 loop in `run_turn_body`. A batch of one call (the common case) takes the same path as a serial segment.

### 7.1 Partition

`fn partition_segments(eligible: &[bool]) -> Vec<Segment>` (pure; `Segment { start: usize, end: usize, parallel: bool }`, half
open range over `tool_calls`). Each maximal run of consecutive `true` values is one segment with `parallel: true` (a run of one is
allowed and behaves serially); each `false` is its own segment with `parallel: false`. Segments cover the batch exactly once, in
order.

Worked example, calls `[c0, c1, c2, c3]` with eligibility `[p, p, b, p]` (p eligible, b barrier) and `n >= 2`:
- segments: `{0..2, parallel}`, `{2..3, serial}`, `{3..4, parallel}`;
- segment 0: `c0` and `c1` are admitted in order and run overlapped; `c0` is persisted when done, then `c1`;
- segment 1: `c2` is admitted only after `c1` is persisted, runs alone, is persisted;
- segment 2: `c3` is a run of one; it starts only after `c2` is persisted;
- tool rows are persisted in the order `c0, c1, c2, c3`; `c3` never overlaps `c0` or `c1`.

With `n = 1`, every segment is driven with `buffered(1)`, which pulls the next admission only after the previous result was
yielded and post-processed: identical to today's order of effects.

### 7.2 Stream shape

For each segment, inside the turn body (so a cancel or the deadline dropping the body drops it):

```rust
let mut results = futures::stream::iter(segment_calls)
    .then(|call| admit(call))            // serial, call order; Prepared (ready refusal, or Admitted)
    .map(|prepared| execute(prepared))   // one future per call, none polled until buffered polls it
    .buffered(n_segment);                // n_segment = min(n, segment length); yields in call order
while let Some(done) = results.next().await {
    post(done).await?;                   // serial, call order
}
```

- No `tokio::spawn`, no `JoinSet`, no detached task: dropping `results` drops every in-flight call, which runs
  `JobCleanupGuard` (deletes the Job) and sends MCP `notifications/cancelled`.
- `buffered(k)` polls up to `k` execute futures concurrently and pulls the next admission whenever fewer than `k` results are
  pending (running or finished and not yet yielded). So call `j` starts executing as soon as it is admitted, while call `j+1` is
  being admitted, and admission runs at most `k` calls ahead of the call being post-processed.
- Consequence, documented: the admission of call `j+1` (quota, re-authorization, schema, `on_tool_call` guards) sees the state
  from before call `j`'s execution. This is acceptable because an opted-in tool vouches it has no cross-call ordering
  dependency, and every other call is a barrier that is admitted only after everything before it was persisted.
- Post-phase pause (R2a): the consumer loop does not poll `results` while `post` awaits its database writes. While a result is
  persisted, in-flight siblings' futures and the next admission are not polled; their external work (Job pods, server-side MCP
  calls) keeps running. Siblings' progress pauses during each ordered post step. Accepted and documented.
- A debug line `parallel tool segment` (size, concurrency) is logged when a parallel segment has two or more calls (D20).

### 7.3 Phases

**Admit** (serial, call order): exactly the body of today's `admit_tool_call` (task-result marker refusal, `tool_invocation`
quota, visibility lookup, re-authorization, argument schema, `on_tool_call` guards with rewrite, egress gate, approval gate), with
one change: it takes the shared `&GuardAuthz` memo of D12. A refusal becomes that call's ready result (`Prepared::Refused`) and
is not executed. Approval cannot occur in a parallel segment (condition 5). For a serial segment this is the existing
single-call path, including the approval prompt. An `Err` (quota or policy infrastructure) is carried through the stream as an
`Err` item.

**Execute** (concurrent in a parallel segment): one future per admitted call, taking `deps`, `ctx`, shared references only and no
`&mut`:
1. mark the call dispatched (section 8.2) and note `Instant::now()`;
2. dispatch: `dispatch_tool_call` for a builtin (serial segments only; it keeps its `&mut TurnRichState`, passed as
   `Option<&mut TurnRichState>` that is `Some` only for a serial segment) and a new `dispatch_external_tool_call` for the
   registry and capability arms, which never touch `rich` and take none (the registry and capability arms of today's
   `dispatch_tool_call` are moved into it; `attach_task` is inside the capability arm and stays there, D18);
3. `hooks::prepend_modified_note` when a guard rewrote the arguments (as `run_one_tool_call` does today);
4. the `on_tool_result` guard (`hooks::run_tool_result_hooks`); its notices go straight to the trail with the call's position `(batch, call)`
   (section 9.2), as today they go straight in, so they survive a cancel;
5. return `Executed { idx, result, record: ToolRecord, passed: bool, failure: Option<FailureCode>, duration_ms }`.

An `Err` from step 2 or 4 is an infrastructure error (section 8). A `JobRunner` error is already a per-call
`tool_unavailable` result (typed failures) and is not an `Err`.

**Post** (serial, call order, as the ordered stream yields), per call: `trail.metrics().record_tool(...)` with the call's
`duration_ms`; `trail.record_failure` before the row is persisted (so a persist failure still carries it); for `read_attachment`
whose result guard did not pass, `rich.discard_tool_media(tool_use_id)` (moved here from the end of `call_and_guard_tool`,
D10); `rich::normalize_tool_content` (mutates deliveries and links); the `read_attachment` persisted-label substitution; build
and `append_message` the `tool` row; push it onto `ctxw.messages`. A refused call goes through the same post step.

### 7.4 Refactor boundary

`call_and_guard_tool` and `run_one_tool_call` (`turn/mod.rs`) are replaced by `admit_call` (a thin wrapper over
`admit_tool_call` that produces `Prepared`) and `execute_call`. `ToolCallOutcome` (`Refused` / `Dispatched`) survives as the
internal result of admit-plus-dispatch where tests use it; the 4-tuple return of `call_and_guard_tool` is replaced by `Executed`.
The serial path is literally admit, execute, post with a segment of one. `admit_tool_call`'s signature changes only in that
`guard_authz` is the atomic memo.

### 7.5 Duration

`duration_ms` in `ToolEntry` (`turn/metrics.rs`) keeps today's meaning. Today the loop measures across `call_and_guard_tool`,
which covers admission (quota, guards, and for a gated call the approval wait) plus dispatch and the result guard. The new code
takes the instant at the start of `admit_call` for that call, carries it in `Prepared`, and stops it at the end of
`execute_call`'s result guard. For a call refused in admit, it is the admit time. Time a call spends waiting for its admission
to begin (behind earlier calls' admission or the `buffered(n)` limit), and time its result waits for the ordered post phase,
is excluded, so a serial batch reports exactly what it reports today. Unit-level assertion with a fake whose delay is known
(section 14).

## 8. Errors and cancellation

### 8.1 Infrastructure `Err` and persist failure

Unchanged policy, new mechanism. When a call's admit or execute yields `Err(e)`, or a result's `append_message` fails:
1. stop consuming and drop the stream (in-flight siblings are cancelled: Jobs deleted, MCP calls cancelled);
2. buffered notices of THIS batch whose call position is above the failing position `k` are dropped (`drop_after(batch, k)`, R3a, 9.2), matching the "interrupted" results; earlier batches' and out-of-batch notices are untouched;
3. persist synthetic error results for every id of the batch (all segments, from the failing call onward in call order) that has
   no row, with the texts of 8.2, pushing each onto `ctxw.messages` as `persist_synthetic_error_results` does today;
4. return `Err(e)`.

Ordering guarantee: because results are yielded and persisted in call order, an `Err` from call `k` surfaces only after calls
`0..k-1` were persisted with their real results.

### 8.2 The two synthetic texts

- `TOOL_CALL_FAILED_MESSAGE = "tool call failed before completing"` (existing, `turn/mod.rs`): the call that raised the `Err` (or
  whose real result could not be persisted), and every call that never started (not yet admitted, admitted but its execute future
  never polled, or in a later segment). This is today's behaviour for a serial batch.
- `TOOL_CALL_BATCH_INTERRUPTED_MESSAGE = "tool call interrupted before its result was recorded (another call in the batch failed)"`
  (new, `pub`, beside the other, modelled on `TOOL_CALL_INTERRUPTED_MESSAGE`): every sibling that was dispatched (in flight, or
  finished but not yet persisted). It does not claim the call did not run.

"Dispatched" is a per-call flag set by the first statement of the execute future (an `AtomicBool` per call, owned by the
segment driver). `persist_synthetic_error_results(deps, ctx, ctxw, remaining, interrupted: &HashSet<String>)` takes the set of
ids to give the interrupted text; both existing call sites in a serial batch pass an empty set. The failing call's own id is never
in the set.

### 8.3 Cancel and deadline

Unchanged (D15). `run_turn` drops the body future on `/cancel` or the deadline; every in-flight call future is dropped with it;
`reconcile_unanswered_tool_uses` then reads the database and writes `TOOL_CALL_INTERRUPTED_MESSAGE` ("tool call interrupted before
completing (the turn was cancelled or timed out)") for every unanswered `tool_use` id of the turn's own assistant rows, idempotently
and independent of how far the body got. A call that finished but had not been yielded (a later call finished first) is also
answered by the reconcile text although its tool ran; this is the accepted cost of persisting in call order (section 15).

## 9. Shared state

### 9.1 `GuardAuthz`

`GuardAuthz` (`turn/hooks.rs`) holds `Mutex<HashMap<String, Arc<tokio::sync::OnceCell<bool>>>>`. One method replaces `get`/`set`:

```rust
async fn decide<F>(&self, capability: &str, init: F) -> anyhow::Result<bool>
where F: Future<Output = anyhow::Result<bool>>
{ /* clone the Arc<OnceCell> under the lock, release the lock, then cell.get_or_try_init(|| init).await.copied() */ }
```

The mutex is held only to fetch or insert the `Arc`, never across an `.await`. `get_or_try_init` runs one initialiser at a time
per capability: concurrent callers wait for it, and an `Err` is NOT cached (the next waiter runs its own initialiser), matching
today's behaviour where an `Err` propagated before `set`. A `false` decision is cached like a `true`. The three users switch to
`decide`: `run_phase` for `Payload::ToolResult` and `Payload::ToolCall` (admit side and result side alike), and
`reply_hooks_in_scope`. The invariant kept: each guard capability is authorized, and so audited in `authz_audit`, at most once per
turn however many concurrent calls consult it.

### 9.2 Notices

`NoticeBuffer` (`turn/notice.rs`, keyed by `(hook, capability)`) stores `(pos: NoticePos, text)` per key and keeps the LOWEST
position, where `NoticePos = (batch: u32, call: u32)` compared lexicographically. `batch` is the turn's tool-batch sequence
number (the loop iteration that produced the batch; it starts at 0 and grows by one per batch). `call` is the call's position in
that batch's `tool_calls`. API: `add_at(n: Notice, pos: NoticePos)`; `add(n)` is `add_at(n, (u32::MAX, u32::MAX))`;
`drop_after(batch: u32, call: u32)` removes only entries whose `pos.batch == batch` and `pos.call > call`; `drain` is unchanged
(ordered by key). On an equal position the first added wins, so out-of-batch notices (`on_turn_post`, the task delivery path in
`turn/mod.rs`, anything at turn level) keep today's "first wins". They never share a key with batch notices anyway, because the
key includes the hook. An earlier batch's notice (lower `batch`) beats a later batch's notice for the same key, which matches
the sequential "first wins" across iterations, and `drop_after` never touches an earlier batch or an out-of-batch notice.
`TurnTrail::add_notices` takes the position.

The batch index is the call's position in `tool_calls`. Only `on_tool_result` yields notices inside a batch: the "guard notice"
and the notice carried in the record's `_meta["kubeclaw/notice"]` are one thing (`notices_from` over the hook records reads
`NOTICE_META_KEY`); `on_tool_call` ignores notices. The outcome therefore equals the sequential outcome whatever the completion
order. `drop_after(batch, k)` is called on the failure path (8.1).

### 9.3 Tasks (R1, R1a)

A capability tool in `parallel_tools` whose result carries `_meta["kubeclaw/task"]` creates its task inside dispatch (before the
result guard sees the handle text, so moving it would change what result guards observe). If two such calls overlap, the order
between the tasks is completion order, and which of two overlapping calls gets a per-principal task-cap or quota refusal is
completion order too. Accepted: task ids are opaque, `join_tasks` membership is the model's own argument list, and `list_tasks`
is ordered by `created_at` with no call-order contract. The `tool_result` rows stay in call order. The author guides say so.

### 9.4 Rich state

`TurnRichState` is touched only in `post` and by built-in segments. Nothing in `execute` for an eligible call has `&mut`.

### 9.5 Other shared state

`TurnTrail` metrics, failures and notices are `Mutex`-backed. `TurnApprovals` is `Mutex`-backed and only used by serial segments.
`LiveTurns::consume_budget` is `Mutex`-exact: nested capability-to-capability calls made by overlapping parallel calls draw on the
same budget as before. The MCP client is stateless per call (fresh `initialize` plus a session guard); foreground tool Jobs have a
uuid-suffixed name and their own workspace and scratch volumes, so same-tool concurrent calls are safe.

## 10. Data model and migration

One file, `crates/store/migrations/0064_parallel_tool_calls.sql` (the latest at `0dae5d6b` is `0063_conversation_context.sql`),
mirroring `0052_tool_approval.sql`:

```sql
-- docs/specs/2026-11-08-v2-parallel-tool-calls.md section 10: opt-in concurrency for tool calls within a turn.
-- Defaults keep today's behaviour: nothing runs in parallel.
ALTER TABLE tool_manifest ADD COLUMN parallel_safe BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE capability_manifest ADD COLUMN parallel_tools JSONB NOT NULL DEFAULT '[]';
COMMENT ON COLUMN tool_manifest.parallel_safe IS 'calls may run concurrently with other opted-in calls of one model reply (never when background or approval-gated)';
COMMENT ON COLUMN capability_manifest.parallel_tools IS 'array of the capability''s own tool names (or "*") whose calls may run concurrently with other opted-in calls; hooks are never parallel';
```

No data change, no backfill. Migrations are shared foundations: the whole workspace runs at the end of the cycle.

Rust touch points (compiler-driven; every struct literal gains the field): `ToolManifest`, `ToolManifestRow` (many test
literals, `jobs/fake.rs`, `gateway/credentials.rs:517`), `CapabilityManifest`, `kubeclaw_store::capability::CapabilityRow`
(literals in `store/src/capability.rs` tests, `turn/hooks.rs`, `turn/metrics.rs`, `turn/mod.rs` tests, `turn/approval.rs`,
`turn/tools.rs` tests), `load_all_capability_manifests` / `load_all_tool_manifests` in `turn/tools.rs`. The workload gateway
reads the registry manifest but does not use the new fields (D17 of the design: `/mcp` untouched).

## 11. Admin API and validation

Schema validation is the only structural validation (as for `approval_tools`: `admin/validation.rs` has no `approval_tools`
code). `PUT /admin/v1/tools/:name` and `PUT /admin/v1/capabilities/:name` accept and return the fields; GET returns them always.
Unknown spellings and wrong types are refused 400 by the schema.

New PUT warnings (in `admin/validation.rs`, in the style of `background_warnings`, wired in `admin/registry_routes.rs` after
`background_warnings` in the tool put and after `on_tool_call_warnings` in `put_capability_route`):
- `parallel_safe_warnings(m: &ToolManifest) -> Vec<String>`: when `parallel_safe` is true and `requires_approval` is true:
  `"parallel_safe has no effect while requires_approval is true (approval-gated calls run alone)"`; when `parallel_safe` is true
  and `background` is set: `"parallel_safe has no effect for a background tool (its start returns at once and tasks are created in call order)"`.
  Both can appear.
- `parallel_tools_warnings(m: &CapabilityManifest) -> Vec<String>`: for each `parallel_tools` item `p` that is also gated by
  `approval_tools` (`approval_tools` contains `"*"`, or contains `p` when `p != "*"`):
  `"parallel_tools item <p> is also in approval_tools; gated calls run alone"`. An item `"*"` alongside specific `approval_tools`
  items is a normal pattern and does not warn.

The "item matches no tool" typo check cannot be a PUT warning (a capability's tools are remote and dynamic at PUT time). It is a
WARN at listing time in `turn/tools.rs`, next to the `approval_tools` one, using the existing `unmatched_items` helper:
`"parallel_tools item matches no tool in this listing"` (`unmatched_approval_items` is the `CapabilityRow` convenience wrapper over
`unmatched_items`; a `parallel_tools` wrapper is added or `unmatched_items(&row.parallel_tools, &tools)` is called directly). The
gateway listing does not log it (the gateway ignores `parallel_tools`).

`docs/ADMIN-API.md` documents the fields and the warnings (section 13). Upgrade note (CHANGELOG): register the new fields only
after the coordinator upgrade, because an older coordinator's schema refuses them (`additionalProperties: false`).

## 12. Test vehicles

### 12.1 fake-llm: `CALL_TOOLS`

`reference/fake-llm/src/lib.rs`. New directive, a user-message text starting `CALL_TOOLS:` followed by a JSON array:

```
CALL_TOOLS:[{"name":"echo__sleep","input":{"ms":4000}},{"name":"echo__sleep","input":{"ms":4000}}]
```

- Each element is an object with a non-empty string `name` and an object `input`. 1 to 8 elements. Anything else (not JSON, not an
  array, empty array, more than 8, missing `name`, non-object `input`) is an `Err` from `decide_reply`, i.e. the existing `400`
  with a message, like a malformed `CALL_TOOL:`.
- The reply carries one `tool_use` block per element, in order, ids `toolu_fake_01`, `toolu_fake_02`, … (two-digit, 1-based),
  `stop_reason: "tool_use"`. A single-element `CALL_TOOLS` is equivalent to `CALL_TOOL`.
- The prefix `CALL_TOOLS:` is tested before `CALL_TOOL:` (the latter's prefix does not match the former, but the scan order is
  stated so a future edit keeps it) and, like `CALL_TOOL:`, the directive is found by the same backward scan over the trailing
  user messages and wins over the image echo.
- `ScriptedReply` gains `ToolUses(Vec<ToolUseCall { id, name, input }>)` (existing `ToolUse` is unchanged). `content_block`,
  `non_streaming_body` (a `content` array of N blocks) and `streaming_events` (block index `i` per call: `content_block_start`,
  at least two `input_json_delta` fragments via `split_into_fragments`, `content_block_stop`; one `message_delta` with
  `stop_reason: "tool_use"`) handle it. After the tool results arrive, the existing tool-result rule answers
  (`tool result received: …`), so the turn ends.
- The top-of-file directive list documents `CALL_TOOLS:`.

### 12.2 capability-echo: `sleep` and `sleep_serial`

`reference/capability-echo/src/main.rs` (`slash_tools_list`, and the async `tools/call` section that already holds `embed`,
`chat` and `fetch_attachment`, which cannot use the synchronous `handle_tools_call_for`):

- `sleep`: arguments `{"ms": integer, 0..=10000}` (required; schema `minimum 0`, `maximum 10000`). It records
  `start_ms` = wall clock in milliseconds since the Unix epoch at entry, awaits `tokio::time::sleep(ms)` (never a blocking sleep:
  concurrent calls must overlap in one process), records `end_ms` the same way, and returns
  `{"content":[{"type":"text","text":"{\"start_ms\":<u64>,\"end_ms\":<u64>}"}],"isError":false}`: the text is compact JSON with
  exactly those two integer members. A missing, non-integer or out-of-range `ms` is an `isError` result with a short text.
- `sleep_serial`: byte-for-byte the same behaviour and result shape under another name. It exists so an e2e batch can contain a
  timestamped barrier (a call the capability's `parallel_tools: ["sleep"]` does not list) next to listed `sleep` calls.
- Neither is a hook; neither is gated or background. The `tools/list` unit tests and any tool-count assertions in the crate and
  in `capability_conformance` are updated.

### 12.3 Coordinator test fakes

New test-only facilities (names are the plan's to finalise):
- `FakeCapability` (`capability/fake.rs`): a rendezvous latch per tool (`call_tool*` waits until `n` calls are in flight or a
  generous timeout elapses, so a broken implementation fails instead of hanging) and an `in_flight_peak()` counter, plus the
  existing `with_delay`.
- `FakeJobRunner` (`jobs/fake.rs`): the same latch and peak counter on `run`.
- A fake guard capability whose `on_tool_result` holds a latch (for the authz race) and returns a per-call notice.

## 13. Docs

Every file below changes; each change is one or two sentences, pinned by `e2e/tests/docs_parallel_tool_calls.rs`.

- `docs/specs/2026-09-12-v2-m2a-coordinator-runtime.md` line 118: replace "**sequential within a turn, parallel when the model emits
  parallel tool calls**" with "sequential within a turn by default; the calls of one model reply that the operator marked
  `parallel_safe` or listed in `parallel_tools` run concurrently up to `KUBECLAW_TURN_TOOL_CONCURRENCY`
  (`docs/specs/2026-11-08-v2-parallel-tool-calls.md`)".
- `docs/specs/2026-10-22-v2-tool-approval.md` 4.2 (line ~206): "calls within a turn are sequential" becomes "approval-gated calls
  never overlap any other call (they are barriers in the parallel schedule, `2026-11-08-v2-parallel-tool-calls.md`)".
- `docs/INSTALL.md`: (a) environment table, a row `KUBECLAW_TURN_TOOL_CONCURRENCY | 4 | Per turn: how many opted-in tool calls
  (registry tools with parallel_safe, capability tools in parallel_tools) of one model reply run at once, 1..=8, digits only;
  1 disables concurrency; anything else aborts startup. Turns of different users still run concurrently. | all`; (b) the shared
  memory paragraph (line ~2054): "foreground tool Jobs have no cap (the calls of one turn run one after another, …)" becomes
  "foreground tool Jobs have no coordinator-wide cap; up to KUBECLAW_TURN_TOOL_CONCURRENCY Jobs of one turn run at once when the
  tools are parallel_safe, so the worst case is the ceiling times that number times the turns running at once"; (c) a short
  "Parallel tool calls" subsection under the tool-Job material: what the two flags do, the per-turn bound, and that a coordinator-wide
  cap is a known limit (use a ResourceQuota).
- `docs/tool-author-guide.md`: a `### parallel_safe` section after `### requires_approval` (line ~128) and the manifest-field list at
  line ~47: "Optional boolean, default false. The operator sets it to say concurrent calls of this tool, for the same user and conversation,
  are safe; your tool must tolerate that, and a retry is a separate call. It is ignored for a background or approval-gated tool."
- `docs/capability-author-guide.md`: a new section after 5f-1: "5f-2. Parallel calls (`parallel_tools`)": the list shape (same as
  `approval_tools`), "your server may receive concurrent `tools/call` requests for the same user and conversation from one turn, but
  never two concurrent turns for one conversation", the typo WARN, gated-wins, the task completion-order sentence ("a tool whose
  results start tasks may be listed in `parallel_tools`, but tasks started by overlapping calls are created in completion order"),
  and the admission-sees-pre-execution-state sentence; add `parallel_tools` to the manifest field list.
- `docs/ADMIN-API.md`: the tool manifest paragraph (line ~367/371) mentions `parallel_safe` (always present in GET); the capability
  table (line ~401) gains a `parallel_tools` row beside `approval_tools`; the PUT warnings list gains the three warnings of
  section 11 and the completion-order sentence.
- `docs/scenario-gaps.md`: scenario 3 table row (line ~20) and the item at line ~111 (and its stale `turn/mod.rs:2434-2441` reference)
  marked delivered: "Tool calls in a turn run concurrently for opted-in tools ✔ (`parallel_safe`, `parallel_tools`,
  `KUBECLAW_TURN_TOOL_CONCURRENCY`, results in call order)"; the "sequential dispatch is only a code comment" docs line (~117) updated.
- `CHANGELOG.md` `[0.1.0]` (the tag does not exist): an Added entry for the two flags, the env var, migration `0064`, the
  `CALL_TOOLS` and echo `sleep` vehicles; the
  upgrade note of section 11.
- `docs/PROJECT-STATE.md`: state and the deferred follow-ups of section 15.
- Code comments made true: the "Step 9: sequential within a turn" comment in `turn/mod.rs`; the `JobRunner::run` doc comment
  (`jobs/mod.rs` ~235-241, which wrongly describes `join_all`); the `job_name` doc comment in `jobs/k8s.rs` (~562-566).

## 14. Testing

All three levels apply. Per the repo rule the end-of-cycle run is: the full workspace unit + integration run (shared foundations
change: migration, proto schemas, `config.rs`), this feature's e2e files, the e2e files mapped to the changed paths and the smoke set.

Unit (no cluster, fakes):
- `config.rs`: `turn_tool_concurrency_parses_within_bounds` (unset = 4; `1` and `8` accepted; `0`, `9`, empty, `-1`, `+4`, ` 4`, `4 `,
  `four`, `4.0`, non-ASCII digits, non-UTF-8 refused with an error naming `KUBECLAW_TURN_TOOL_CONCURRENCY`); the `from_env` wiring
  and the default literal.
- `turn/control.rs`: `tool_concurrency_defaults_to_4_and_with_tool_concurrency_clamps`.
- `turn/mod.rs` (or a new `turn/schedule.rs`): `partition_segments` table: `[]`, `[b]`, `[p]`, `[p,p,p]`, `[b,b]`, `[p,p,b,p]` (the worked
  example of 7.1), `[p,b,p]`, `[b,p,p,b]`; segments cover the batch exactly once in order.
- `turn/tools.rs`: the eligibility matrix for `parallel_eligible` over registry (`parallel_safe` x background x `requires_approval` x
  `Unbound` / `Bound{false}` / `Bound{true}` / `ImageMismatch`), capability (`parallel_tools` `"*"` / exact / near-miss case /
  empty x `approval_tools` overlap), builtin (never), and an unknown name (barrier, still "unknown tool"); the `parallel_tools`
  typo reuse of `unmatched_items`.
- `store`: `parallel_list_allows` (`"*"`, exact, case-sensitive, empty, near miss); `parallel_tools_from_db` tolerant read;
  `tool_gates_from_db` (object, non-object fails closed to gated, non-boolean member).
- `proto` (`schema.rs`, `tests/schemas.rs`): `tool_manifest_parallel_safe_accepts_bool_refuses_string_and_null`;
  `capability_manifest_parallel_tools_items` (accepts `"*"`, names, 64 items; refuses 65 items, duplicates, `""`, `"a/b"`,
  `"a.b"`, a 65-character name, a non-array).
- `admin/validation.rs`: the warnings of section 11 with exact texts: neither, each, both for `parallel_safe`; overlap table for
  `parallel_tools` (`"*"` vs `["*"]`, `"*"` vs `["send"]`, `["send"]` vs `["send"]`, `["read"]` vs `["send"]`).
- `turn/notice.rs`: `the_lowest_position_wins_whatever_the_order_added` ((0,2) added first, then (0,1); (0,1) wins);
  `an_earlier_batch_beats_a_later_batch` ((0,3) beats (1,0)); `an_equal_position_keeps_the_first`; `add_is_position_max`;
  `drop_after_removes_only_later_calls_of_that_batch` ((0,3) and (MAX,MAX) survive `drop_after(1, 0)`; (1,1) is removed, (1,0)
  stays); the existing tests unchanged.
- `turn/hooks.rs`: `guard_authz_runs_one_initialiser_for_concurrent_callers` (a latch inside the init), `guard_authz_does_not_cache_an_err`
  (first `Err`, second call retries and succeeds), `guard_authz_caches_a_false_decision`, `guard_authz_is_per_capability`.
- `turn/mod.rs`: `persist_synthetic_error_results_uses_the_interrupted_text_only_for_ids_in_the_set`; the two constants' exact text.
- `reference/fake-llm`: `call_tools_builds_n_tool_use_blocks_with_numbered_ids`; malformed variants (not JSON, not an array, empty, 9
  elements, missing `name`, non-object `input`) are `Err`; `call_tool_is_unchanged`; the non-streaming body has N `content`
  blocks and `stop_reason: tool_use`; the streaming events have a start, two or more deltas and a stop per index; the directive is
  found through the trailing-user-message scan and beats the image echo.
- `reference/capability-echo`: `sleep_returns_timestamps_around_the_sleep` (`start_ms <= end_ms`, `end_ms - start_ms >= ms`),
  `sleep_with_zero_ms`, `sleep_refuses_a_missing_non_integer_or_over_10000_ms`, `sleep_serial_matches_sleep`, `tools_list_includes_both`,
  and two concurrent `sleep` calls overlap in one process.

Integration (`crates/coordinator/tests/parallel_tool_calls_turn.rs`, real Postgres via `kubeclaw_test_support`, FakeLlm batches,
fakes of 12.3; deterministic latches, no wall-clock thresholds):
- `two_eligible_calls_are_in_flight_together` (rendezvous latch; registry via fake JobRunner and capability via FakeCapability);
- `results_are_persisted_in_call_order_when_the_second_finishes_first`;
- `a_barrier_between_eligible_calls_serialises_them` and the mixed `[p, p, b, p]` batch (peak in flight 2, the barrier and the last
  call alone, rows in call order);
- `a_builtin_is_a_barrier` and the existing `Revoker` test (`typed_tool_failures_turn.rs`) still passes unchanged;
- `a_gated_call_never_overlaps_and_still_prompts` (`requires_approval`, `approval_tools`, an egress profile with
  `requires_approval`, and `ImageMismatch` refusing in place);
- `concurrency_1_behaves_like_the_sequential_loop` (peak in flight 1, same rows and metrics);
- `nothing_opted_in_is_unchanged_at_the_default_of_4` (the existing coordinator suites run unmodified);
- `an_infrastructure_error_mid_run_drops_the_siblings` (call `k` raises; calls `0..k-1` hold their real results; `k` and the never
  started get `TOOL_CALL_FAILED_MESSAGE`; a sibling already executed gets `TOOL_CALL_BATCH_INTERRUPTED_MESSAGE`, not "failed
  before completing"; the dropped siblings' Jobs/MCP calls are cancelled in the fakes; buffered notices above `k` are dropped);
- `a_result_persist_failure_synthesises_the_rest`;
- `cancel_mid_run_reconciles` and `the_deadline_mid_run_reconciles` (every unanswered id gets the reconcile text; no duplicate row);
- `quota_exhaustion_refuses_in_call_order` (a bucket allowing two of three: calls 1 and 2 run, call 3 is the refusal, whatever the
  finish order);
- `an_admission_refusal_inside_a_segment_is_that_calls_ready_result_and_siblings_run`;
- `admission_runs_ahead_of_execution_by_at_most_n` (with `n = 2` the third admission, observed through a recording
  `on_tool_call` guard, does not start until the first result was persisted);
- `on_tool_call_rewrite_applies_per_call_in_a_segment`;
- `the_result_guard_authz_is_audited_once_per_capability_under_concurrency` (a latch inside a fake guard holds two concurrent
  authorizations; exactly one `authz_audit` row) and `a_guard_authz_error_on_the_first_try_is_retried_by_the_next_call`;
- `notices_follow_call_order_not_completion_order` (completion reversed; lowest batch index wins);
- `two_parallel_calls_that_start_tasks_each_get_their_own_handle` (R1a: both tasks exist, each `tool_result` carries its own
  handle, the `tool_result` rows are in call order; nothing is asserted about task creation order);
- `duration_ms_is_measured_inside_execute` (a fake with a known delay, a second call queued behind admission: its `duration_ms`
  covers its own admission and execution but excludes the wait for the earlier call; read through an opted-in `on_turn_post` metadata);
- `a_slow_persist_does_not_break_ordering` (R2a; a fake delay on persist);
- `a_background_tool_with_parallel_safe_set_by_hand_is_a_barrier`;
- `typed_failures_are_recorded_in_call_order`;
- `rich_results_from_a_segment_are_normalised_in_call_order` (deliveries and links);
- `an_unknown_tool_name_in_a_batch_is_a_barrier_with_the_unknown_tool_result`.
- Store (`crates/store/tests/`): `parallel_safe_round_trips_through_put_get_and_list`, `parallel_tools_round_trips_and_a_change_counts_as_a_manifest_change`,
  `rows_that_predate_migration_0064_read_not_parallel`; `load_all_tool_manifests_carries_parallel_safe_and_requires_approval`
  (the fold, both bits independently) and `load_all_capability_manifests_carries_parallel_tools` in `turn/tools.rs`.
- Admin (`crates/coordinator/tests/admin_registry.rs`): PUT accepts both fields and GET returns them (always present), the schema
  refusals are 400, the warnings appear in the PUT response.

End-to-end (`e2e/tests`, cluster, `ensure_control_plane()`, the device or http channel with fake-llm and capability-echo, tests
run with `--test-threads=1`):
- `e2e/tests/parallel_tool_calls.rs`:
  - `two_sleep_calls_overlap_only_when_the_capability_lists_the_tool` (R7): the same two-call batch
    `CALL_TOOLS:[{"name":"echo__sleep","input":{"ms":4000}},{"name":"echo__sleep","input":{"ms":4000}}]` is run twice, first with
    `echo` registered without `parallel_tools` (assert no overlap: the first call's `end_ms <= ` the second's `start_ms`), then with
    `parallel_tools: ["sleep"]` (assert overlap: `A.start < B.end` and `B.start < A.end`). Both runs assert the assistant row has
    exactly 2 `tool_use` blocks and the two tool rows are in call order. Timestamps, not wall-clock thresholds.
  - `a_mixed_batch_serialises_around_the_barrier_and_keeps_call_order`: `[sleep, sleep_serial, sleep]` with
    `parallel_tools: ["sleep"]`: `sleep_serial` starts after call 1 ends, call 3 starts after `sleep_serial` ends, and the tool rows
    are in call order.
- `e2e/tests/docs_parallel_tool_calls.rs` (no cluster): the section 13 sentences are pinned; the env row; the three warnings' text;
  the two synthetic texts are in the source.
- Gate wiring: rules in `e2e/gate/affected.map` (`crates/coordinator/src/turn/*`, `crates/store/src/*`, `reference/fake-llm/*`,
  `reference/capability-echo/*` gain `parallel_tool_calls`), measured `<secs> <stem> <n>` lines in `e2e/gate/baseline-durations.txt`,
  `docs_parallel_tool_calls` in `e2e/gate/no-cluster.txt`, and `e2e/tests/gate_selection.rs`, which pins the no-cluster list.
- Existing e2e files that touch the changed surfaces and must still pass: `capability_conformance` (echo tool list), `guard_hooks`,
  `tool_approval`, `hook_notices`, `capability`.

## 15. Risks and accepted limits

Accepted:
- **Per-turn, not global.** The bound is per turn. N turns running at once can start up to N times `n` foreground Jobs; the
  platform has no foreground Job cap and does not claim to protect the database pool or the cluster with this bound. The
  coordinator's pool has 10 connections for everything; per-call dispatch queries are short, and a starved acquire fails that call
  after sqlx's acquire timeout. A coordinator-wide concurrency cap is a named follow-up.
- **Admission sees pre-execution state.** Quota, re-authorization, schema and `on_tool_call` guards for call `j+1` run before call
  `j` finishes. A revoked grant or a quota consumed by call `j` is not visible to `j+1`'s admission. Only opted-in calls are
  affected; every other call is admitted after everything before it was persisted.
- **`on_tool_call` latency is not overlapped within a call** (it overlaps execution of earlier calls only); deployments with
  mandatory `on_tool_call` guards see less speed-up.
- **Sibling progress pauses during each ordered post step** (R2a). External work continues; polling does not.
- **Finished-but-unyielded results are lost on cancel.** Results persist in call order, so a call that finished before an earlier
  one is answered by the cancel reconcile text if the turn is cancelled before it was yielded, although its tool ran. Today a
  cancel also loses the in-flight call; the new case is a finished one.
- **Metrics and typed failures are recorded in the post phase**, so a cancel loses those of finished-but-unyielded calls.
- **Tasks started by overlapping parallel calls are created in completion order** (9.3); which of two overlapping calls gets a
  quota or task-cap refusal is completion order.
- **A parallel segment's calls to one capability each open a fresh MCP session** (stateless client); a capability must tolerate
  concurrent `tools/call` requests for one user and conversation (author guide).
- **Typos in `parallel_tools` fail safe** (the tool stays serial) and are logged as a WARN on each listing.

Follow-ups (recorded in `docs/PROJECT-STATE.md`, none built here):
1. A coordinator-wide cap on concurrent foreground tool Jobs.
2. Parallel built-ins (read-only ones such as `list_*` and `read_message`).
3. MCP `readOnlyHint` as an advisory input, if a scenario needs capability-declared safety.
4. Overlapping the `on_tool_call` guard with admission of the same call; partial-result streaming.
5. The workload gateway `/mcp` path.

## 16. Migrations

One file, `0064_parallel_tool_calls.sql` (section 10). The definitions there are final.

## 17. Reconciliations with the design (code facts)

The approved design assumed several things the code does not match; the spec's resolution follows the design's intent.

| # | Design assumption | Code at `0dae5d6b` | Resolution here |
|---|---|---|---|
| C1 | `parallel_eligible(&self, profile_requires_approval: bool)` | R5 needs `ImageMismatch` to be a barrier; a bool cannot say so. The egress gate is evaluated inside `admit_tool_call`, after the `on_tool_call` guards | `parallel_eligible(&self, &EgressGate)`; the gate is resolved at partition time too (pure) (section 6) |
| C2 | The `load_all_tool_manifests` SELECT is at the 16-tuple limit, fold the new column | True, and the store's `ToolRow`/`TOOL_COLUMNS` (`get_tool`, `list_tools`) are at 16 too; the existing folds are `background` and `run_as` | Fold `requires_approval` and `parallel_safe` into one value in both readers (4.2) |
| C3 | D16: reuse `unmatched_approval_items` for an admin PUT warning | `unmatched_approval_items` and `unmatched_items` are called only when listing capability tools (`turn/tools.rs`, `gateway/mcp.rs`), never from the admin routes | No PUT-time typo warning; a WARN at listing time; PUT warnings are the static ones (section 11) |
| C4 | `GuardAuthz` is used by on_tool_call/on_tool_result | It is also used by `reply_hooks_in_scope` (`on_turn_reply` plan) | All three sites switch to `decide` (9.1) |
| C5 | A call's `_meta["kubeclaw/notice"]` notice and a guard notice are two notice sources | One source: `notices_from` over the hook records reads `NOTICE_META_KEY`; `on_tool_call` ignores notices | One notice per call per (hook, capability), position = (batch sequence, call index) (9.2) |
| C6 | `docs_env_reference.rs` | It is `crates/coordinator/tests/docs_env_reference.rs`, not under `e2e/` | Cited with the real path (section 5) |
| C7 | `parse_bounded_seconds`-style parse | `parse_bounded_seconds` is `u64`, seconds-named, but generic and already reused for non-time values (`parse_oidc_clock_skew`) | `parse_turn_tool_concurrency` wraps it (section 5) |
| C8 | Docs "promise sequential execution": `jobs/mod.rs:235`, `k8s.rs:562` | Those two comments claim the OPPOSITE (a batch run by `join_all`, which no caller does); the Step 9 comment and INSTALL.md say sequential | All five are rewritten to the new truth (section 13) |
| C9 | R4: dispatched siblings get the new text, never-started get "failed before completing" | Does not say which text the failing call itself gets | The failing call keeps `TOOL_CALL_FAILED_MESSAGE`, as today (8.2) |
| C10 | R7: the barrier in a mixed e2e batch is "echo tool not listed" and its start/end are asserted | The existing `echo` tool returns no timestamps | capability-echo gains a second timestamped tool `sleep_serial` (12.2) |
| C11 | `execute` takes no `&mut`; `discard_tool_media` moves to post | `dispatch_tool_call` takes `&mut TurnRichState` for its built-in arm only; `call_and_guard_tool` calls `discard_tool_media` for `read_attachment` | Registry/capability arms move to a rich-free `dispatch_external_tool_call`; builtins keep the old signature in serial segments; discard moves to post (7.3) |
| C12 | D17 duration: "per-call duration metrics still measured per call" | Today the loop times `call_and_guard_tool`, which includes admission and any approval wait | Kept: measured from the start of the call's own admission to the end of its result guard; queueing excluded (7.5) |
| C13 | Line refs `T/mod.rs ~2623-2744` | The Step 9 comment and loop start near line 2621 and end near 2745 at this base | Cited by function and comment, not line |
| C14 | Store `CapabilityRow` | There are two: the public struct (`store/src/capability.rs`) and a private tuple alias of the same name in `registry.rs` | Both get the column; named explicitly (4.3) |

## 18. Amendments

| # | section | change | evidence |
|---|---|---|---|
