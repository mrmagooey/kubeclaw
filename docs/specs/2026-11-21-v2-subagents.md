# v2 subagents: coordinator-run agent loops (`kubeclaw/run_agent`, `kubeclaw/start_agent`)

Status: approved r6 (auto-develop; coherence review: round 1 rejected r2, round 2 rejected r3 on one blocking gap, round 3 approved r4; round-3 plan notes folded in as r5, see §10).
Date 2026-11-21. Base: `main`. Closes the remaining core half of `docs/scenario-gaps.md` scenario #3
("web search with subagents"). Builds on parallel tool calls (`2026-11-08-v2-parallel-tool-calls.md`), tool-call ask
(`2026-11-12-v2-tool-call-ask.md`), background tasks (`2026-10-06-v2-background-tasks.md`), task join
(`2026-10-30-v2-task-join.md`) and tool-call rationale (`2026-11-21-v2-tool-call-rationale.md`).
Amended by `docs/specs/2026-12-24-v2-long-running-tools.md` (the run tool set rule): a background registry tool without `background.reporting` is offered to a BACKGROUND run and runs in-line; every other exclusion stands.

User request (verbatim): "I would like proper subagent execution available in kubeclaw core, plan what this would
look like", then "Deliver this using auto-develop".

## 1. Problem

Today a "subagent" is a T2 capability (or a T3 background tool Job such as `workflow_run`) running its own model loop
through the gateway's `/v1/messages` under a delegation token. Core cannot close these gaps from outside:

1. **No registry tools.** A capability reaches other capabilities through `/mcp` only; tool Jobs are not `/mcp`
   targets (risk 114). A research subagent cannot call `tool-http-get`.
2. **The per-call gates would have to be rebuilt in a lower tier.** Re-authorization against grants ∩ ceiling, guards,
   Job dispatch and egress live in the coordinator (T0).
3. **No guard coverage.** `/v1/messages` output and `/mcp` results returned to a capability are outside
   `on_tool_result` and `on_turn_reply` (author guide §5n items 2 and 11).
4. **No lineage.** Nothing links a nested call to the turn and tool call that caused it.
5. **No context isolation primitive.** A subagent's working context must never enter the parent's window; only its
   result does.

The platform piece is the **loop**: an authorized model ↔ tool iteration with a narrowed tool set and a private
transcript, run in T0. What a subagent is *for* (prompt, tools, limits) is operator data (profiles).

## 2. Goals and non-goals

Goals:
- `kubeclaw/run_agent {profile, task}`: a foreground subagent whose result is the tool result in the same turn;
  several run concurrently through the existing parallel segment.
- `kubeclaw/start_agent {profile, task, deadline_seconds?}`: a background subagent that is a task (`source = 'agent'`),
  delivered by the existing follow-up path and joinable with `kubeclaw/join_tasks`.
- Operator-defined agent profiles (system prompt, model, tool allow-list, limits), RBAC-gated per profile.
- Every existing per-call gate applies unchanged inside a run: re-authorization, argument validation, `on_tool_call`
  and `on_tool_result` guards (mandatory `scope: "all"` included), quotas, Job sandbox, egress, rationale.
- Lineage: an `agent_run` row with the parent turn and tool-use ids; every `authz_audit` row written for a call inside
  a run (re-authorization, hook, approval refusal) carries `agent_run_id`.
- Per-run usage (tokens, model calls, tool calls) recorded and exposed to admins.

Non-goals (v1, each a follow-up in §9):
- Nested subagents (a run is offered no built-ins, so it cannot start runs).
- Attachments passed into a run or produced by it for the user; images inside a run (`images_enabled = false`).
- Approval inside a run: statically gated tools are removed; a guard `ask` is refused (§4.3).
- Background registry tools and capability tasks inside a run (removed / ignored, §4.3).
- A persisted run transcript; compaction inside a run (a final report call instead, Q10).
- Starting runs from the gateway (capabilities, `workflow_run` nodes); resuming runs after a coordinator restart.

## 3. Decision log

| # | Question | Options considered | Chosen | Why | Confidence |
|---|---|---|---|---|---|
| Q1 | Where does the loop run? | (a) coordinator T0; (b) orchestrator capability; (c) tool Job | (a) | Only T0 holds the per-call gates and may dispatch Jobs; (b)/(c) are the status quo (gaps 1-4). | high |
| Q2 | How is the loop built? | (a) extract `run_turn_body` into a shared engine; (b) a new outer loop reusing the per-call pipeline | (b), with `run_turn_body` untouched. The pipeline (`admit_call` → `execute_*` → `finish_call` → `post_call`, the segment drivers, `end_batch_on_failure`, `persist_synthetic_error_results`) gains ONE abstraction, `Transcript` (§4.3), replacing its direct `append_message` calls; the run keeps an in-memory `LoadedContext` with synthetic ids so `context::estimate` works unchanged. The run's own stream collector (≈40 lines, no `send_chunk`, no covered-turn logic) reuses `rationale::strip` and `is_output_truncation`. Task 1 is a compile spike: a nested `drive_serial_segment` reached from the dispatch of a parallel-eligible call (Send + async recursion, boxed); the plan does not proceed past task 1 if it fails. | The pipeline holds all security; the outer turn loop is turn-only (inbound attachments, `on_turn_pre`, streaming, reply guards, compaction). Not touching `run_turn_body` keeps the most load-bearing code unchanged. | medium |
| Q3 | One tool with `background`, or two? | (a) one; (b) `run_agent` + `start_agent` | (b) | Parallel eligibility is decided per `VisibleTool` before arguments are read (`parallel_eligible`, tools.rs:194). `run_agent` is eligible, `start_agent` is not (task starts are serial). The parallel spec's D4 (built-ins never eligible) rests on read-after-write semantics of built-ins; a run is self-contained, so the reason does not apply. | high |
| Q4 | Profiles required? | (a) operator profiles; (b) model-written prompts; (c) both | (a) + seeded `general` | Idea 4: nothing the model writes widens anything; `task` carries per-run instructions. | high |
| Q5 | Seeded `general` tools | (a) `"*"` (inherit, still ∩ parent visible); (b) `[]` | (a), with NO role granted `agent:general` | Inheriting cannot widen (Q6); the grant is opt-in like `llm:embeddings`; `[]` would make the seed useless for scenario #3. | medium |
| Q6 | A run's tool set | (a) parent visible ∩ profile; (b) profile alone | (a), minus: every built-in; every statically approval-gated tool (`approval::gated_with`); every background registry tool (`background_deadline_seconds` set); every tool whose egress gate is not `Unbound`/`Bound{requires_approval:false}` | Never widens. Built-ins are conversation-level and stay with the parent; gated tools could not be approved (Q7); background tools would create tasks that outlive the run. | high |
| Q7 | Guard `ask` and approvals inside a run | (a) prompt via parent session; (b) refuse | (b) in both modes: an inner ctx has `kind = AgentRun`, so the existing `ctx.kind != Inbound → Refusal::NoUser` (mod.rs:824) refuses before any approval slot is used. Each run has its OWN `TurnApprovals` and `GuardAuthz` | The approval registry has one slot per conversation (approval.rs:574) and is safe in parallel segments only because admission is serial there; concurrent runs would collide. Fresh per-run state also stops a decline in one run poisoning a sibling. | high |
| Q8 | Identity, context and delegations | (a) reuse parent ctx; (b) new identity | Foreground: a clone of the parent `TurnContext` (same `turn_id`, `origin`, `native_identity`) with `agent_run = Some(id)`, `kind = AgentRun`. Background: `conversation`, `principal`, `channel_instance`, `conversation_ref` copied from the parent ctx at start (also on the task row), a fresh `turn_id` registered in `LiveTurns` only (not `TurnControl`, never `bind_turn`), `origin = not direct`, `native_identity = None` | Idea 4. The gateway's turn mode needs only `LiveTurns::is_live` (gateway/mod.rs:739), so delegations and `GET /v1/attachments` work. Not taking a `TurnControl` slot means a background run never blocks the user's next turn. Consequences, documented: per-user service credentials are unavailable to background runs (minted only for direct turns, secrets/resolve.rs:21); a background run has its own nested-call budget (per `turn_id`) while foreground runs share the parent's; guards see a `kubeclaw/turn_id` with no `on_turn_pre`. | medium |
| Q9 | Transcript storage | (a) tables; (b) in memory, `agent_run` row only | (b) | Every inner call is audited; a stored transcript adds erasure and retention obligations and a content-reading admin surface. | medium |
| Q10 | Context growth | (a) compaction; (b) stop; (c) stop + final report | (c): before each model call, estimate with `context::estimate` over the in-memory `LoadedContext`; at or above `threshold(window) − max_output_tokens` the run makes ONE final call with no tools and a fixed user line (`kubeclaw-subagent-v1: context limit reached; report what you have found so far`), and ends `context_exhausted` with that text. `max_iterations` ending does the same final call | A research run must still return its findings (scenario #3); compaction needs persisted rows. | medium |
| Q11 | Quota | (a) `agent_run` kind; (b) charge `llm_call` per inner call | (a) once per run, principal only (`charges_channel = false`); inner model calls are NOT charged `llm_call` (the coordinator's own turn calls are not either, mod.rs:3224); inner tool calls charge `tool_invocation` as today (`admit_tool_call`); background starts also charge `task_create`. Migration widens the `quota_bucket` kind CHECK; `QuotaKind::parse/as_str`, admin docs | Mirrors `llm_turn` (one token covers ≤ 25 model calls); iterations × per-turn cap bound model calls. | medium |
| Q12 | Fan-out bounds | — | `KUBECLAW_AGENT_MAX_PER_TURN` default 8 (1..=32) counting both tools; concurrent foreground runs ≤ `KUBECLAW_TURN_TOOL_CONCURRENCY`; inner tool calls of a run are always SERIAL (a run drives only serial segments); `KUBECLAW_AGENT_MAX_BACKGROUND` global running cap, default 50 (1..=1000), checked under the same lock pattern `create_task` uses for jobs (task.rs:365) | Concurrent Jobs per turn ≤ concurrency (8), not 8×8. | high |
| Q13 | Result shape | (a) text; (b) text + rich | text + forwarded `resource_link` blocks (dedup, ≤ 20) | Links flow through `normalize_tool_content` into consulted links; attachments are a non-goal. | high |
| Q14 | Guards and hook contracts | — | The outer `run_agent`/`start_agent` call is `ToolCallSource::Builtin` / `ToolResultSource::Builtin` (no enum change; rewrites refused as for `kubeclaw/*`). Inner calls carry `turn_kind: "agent_run"` (closed-enum bump in both hook arg schemas, CHANGELOG'd; a strict guard that rejects it fails closed, which is safe) and `_meta["kubeclaw/agent_run_id"]`. The run's result passes the parent's `on_tool_result`; the final reply passes `on_turn_reply`. Hook notices from inner result guards are dropped (DEBUG log) | Every byte entering the parent context is guard-reviewable; the only contract change is one enum value and one meta key. | medium |
| Q15 | Inner system prompt | — | fixed core line starting `kubeclaw-subagent-v1` + profile prompt; no instance/operator prompt | Deterministic; scriptable by fake-llm; the operator prompt targets user-facing turns. | medium |
| Q16 | Cancel, deadline, liveness, and who runs a background run | (a) spawn from the turn; (b) the task tick starts it; (c) a `Weak<TurnDeps>` self-handle | Foreground: a future inside the parent's call; bounded by `min(profile.timeout_seconds, parent's remaining turn time)`; parent cancel/deadline/batch failure drops it, inner foreground Jobs are reaped by the existing drop path (jobs/k8s.rs:1260). Background (b): `start_agent` only creates the task row and an `agent_run` row with status `pending`, then signals `deps.agent_wake` (a `tokio::sync::Notify` the scheduler loop also waits on, so the start is immediate, not a tick later). `task_tick` (which holds `Arc<TurnDeps>`, task/mod.rs:143) gains an agent pass: it claims `pending` rows with a CAS to `running` and spawns each under `task::agent`'s in-flight registry (`task id → AbortHandle`); the RAII `LiveTurnGuard` lives inside the spawned future, so every end path deregisters. Abort paths: `cancel_task`; the sweeper's deadline and disabled-principal passes (store functions return ids, the sweep then aborts them in the registry); a per-iteration check (task row still running, principal active) catching conversation deletion and any other DB-side end | Turns only hold `&TurnDeps` (mod.rs:3559); (a) is impossible, (c) adds a self-reference to a struct built in many tests; (b) reuses the one place that already owns the `Arc` and gives one in-flight registry. | high |
| Q17 | Restart | (a) resume; (b) fail | (b): at startup every `agent_run` row still `running` is finished `failed` (`coordinator_restarted`) and its task row (if any) completed failed with the same text. `pending` rows are NOT failed: the first agent pass starts them (a run that never started loses nothing) | Resume needs a stored transcript (Q9). | high |
| Q18 | Observability | — | `agent_run` row; `GET /admin/agent-runs` (filters: principal, conversation, status, profile) and `/admin/agent-runs/:id`, permission `admin:agent_runs`; metrics `kubeclaw_agent_runs_total{profile,mode,status}`, `kubeclaw_agent_run_seconds`, `kubeclaw_agent_tokens_total{direction}`; no Job label (foreground Jobs carry none today, jobs/k8s.rs test pins it) | Trace and bill a run without its transcript. | high |
| Q19 | e2e driver | — | fake-llm: `system` starting `kubeclaw-subagent-v1` scripts from the run's task (or final report) text with the user-message grammar | Deterministic e2e. | high |
| Q20 | Lineage on the main audit path | (a) extend `AuthzRequest`; (b) hook rows only | (a): `AuthzRequest.agent_run: Option<Uuid>` (the `rationale` field, added 2026-11-21, is the precedent), set only by the admit-time re-authorization from `ctx.agent_run`; the SQL engine records it; fakes pass `None`. Hook and approval-refusal writers read `ctx.agent_run` | Gap 4 is a goal; (b) would leave the most important rows unlinked. | medium |
| Q21 | Profiles: snapshot, delete, count | — | Snapshotted at run start; deleting a profile does not affect a running run; delivery of a background result re-authorizes `agent:<profile>` and drops it like any unauthorized task result. At most 20 profiles (PUT refuses the 21st), so offering writes ≤ 20 authz rows per turn (the per-tool-grant precedent) | Bounded audit volume. | high |
| Q22 | Task source `agent` | — | Every two-source site gets an `agent` arm: CHECK constraints (0029, 0061), `create_task` `ensure!`, `via_label` (`agent:<profile>`), `timeout_overdue` CASE, the 0062 trigger, `task_header` (new "subagent" wording: `[background task <id> from subagent <profile> finished: <status>; ...]`, so §4.6 adds no second header for background results), `delivery_resource` (`agent:<profile>`), `list_tasks` source enum, the gateway's task branch (an `agent` task has no service principal: task-mode delegations are never minted for it; its run uses turn mode, Q8). `external_id = agent:<run uuid>`; the `agent:` prefix is reserved like `job:`. The profile name lives in `task.capability` and is presented as `origin_capability` in `on_task_complete` (documented) | Explicit list instead of "unchanged". | medium |

## 4. The interface

### 4.1 The built-ins

`kubeclaw/run_agent` and `kubeclaw/start_agent`, both `{"profile": string, "task": string 1..=16000}`;
`start_agent` also `deadline_seconds` (integer 30..=86400, clamped to `KUBECLAW_AGENT_MAX_DEADLINE_SECONDS`, default
3600). Both are `ToolSource::Agent { mode }`, not `BuiltinTool` impls; every exhaustive match gains an arm
(`egress_gate_of`, `approval::gated`, `parallel_eligible`, hook source mappings, `metrics::tool_identity`, the
built-in checks that skip `args_check` and forbid guard rewrites). Arguments are validated by the agent arm itself;
profile authorization uses the post-guard admitted arguments.

- Offered when the principal holds `invoke tool:kubeclaw/run_agent` (resp. `start_agent`) under the ceiling, at
  least one profile resolves `invoke agent:<name>` under the ceiling, the profile allows the mode, and the ctx is not
  `AgentRun`. Neither tool grant is seeded.
- The description lists the permitted profiles (`name: description`, name order).
- Admission after `admit_tool_call`'s existing steps: profile authorization (unknown ≡ not permitted, fixed text
  `agent profile not available`), per-turn cap (`subagent limit reached for this turn`), background global cap
  (`too many subagents are running; try later`), `agent_run` quota. Refusals are audited `resource = agent:<name>`.

### 4.2 Profiles

Migration `0072_agent.sql`, table `agent_profile`:

| Column | Rule |
|---|---|
| `name` | capability-name rules (`^[a-z0-9]+(_[a-z0-9]+)*$`, ≤ 61) |
| `description` | 1..=300 chars, no control characters (shown to the model) |
| `system_prompt` | 1..=32000 chars |
| `model` | NULL = coordinator model; else the coordinator model or in `KUBECLAW_GATEWAY_ALLOWED_MODELS` (re-checked at run start; stale → `agent profile not available` + WARN) |
| `tools` | JSON array ≤ 128: exact visible names, `"*"`, or `"<cap>__*"` |
| `max_iterations` | 1..=25, default 10 |
| `max_output_tokens` | 1..=`KUBECLAW_MAX_OUTPUT_TOKENS`, default that value |
| `timeout_seconds` | foreground bound 10..=600, default 300 |
| `default_deadline_seconds` | background default 30..=86400, default 3600 |
| `modes` | `foreground`, `background`, `both` (default) |

Seeded `general` (tools `["*"]`, prompt "Complete the task you are given using the tools available, then reply with a
concise report of what you found, citing sources."). Admin `PUT/GET/DELETE /admin/agent-profiles/:name`,
`GET /admin/agent-profiles`, permission `admin:agent_profiles`; CLI `kubeclaw-admin agent-profile put|get|list|delete`.
A PUT whose tool item matches no registered tool or capability prefix warns.

### 4.3 The run loop (`turn::agent`)

Q12 (serial inner segments) is reversed by docs/specs/2026-11-23-v2-subagent-hardening.md D8.

```
admit → insert agent_run (foreground: running; background: pending, then the agent pass claims it) → snapshot profile → effective tools (Q6) → fresh TurnApprovals/GuardAuthz/TurnTrail/TurnRichState
loop i in 0..max_iterations:
    [background] check task row running + principal active, else end cancelled
    estimate(LoadedContext); ≥ threshold − max_output_tokens → final report call (Q10), end context_exhausted
    llm.complete(model, system, messages, tools + rationale property, max_output_tokens)
    collect text + tool calls (rationale stripped); output truncation → drop calls, append OUTPUT_LIMIT_MARKER
    append assistant row to Transcript
    no tool calls → end completed
    partition with the normal eligibility; drive_parallel_segment / drive_serial_segment per segment (hardening D8), with CallEnv{transcript: Memory, ctx: inner ctx, images_enabled: false}
    batch failure Err → end failed (synthetic results already appended by end_batch_on_failure)
after the loop → final report call, end max_iterations
```

`Transcript` is the pipeline's only append API: `async fn append(&self, role, content) -> anyhow::Result<i64>`;
`Conversation(ConversationId)` calls `append_message` (turns, unchanged behaviour); `Memory` returns synthetic
negative ids. The run's `LoadedContext` starts with the task as the single user message. A capability result carrying
`_meta["kubeclaw/task"]` inside a run is ignored with one WARN (the precedent: a nested `/mcp` `_meta` is ignored).

### 4.4 Foreground

The agent arm of dispatch (reached from both the serial and the parallel dispatch paths) runs §4.3 inside the
parent's call future with the Q8 ctx. Parent cancel, deadline or batch failure drops it; a drop guard spawns a detached
task that finishes the row `cancelled`; startup reconcile (Q17) covers a crash.

### 4.5 Background

`start_agent` creates the task (`source = 'agent'`, `capability = <profile>`, `external_id = agent:<run uuid>`,
`origin_tool = 'kubeclaw/start_agent'`) through `create_task` (20 running per user, `task_create`, global cap), then
marks its `agent_run` row `pending` and wakes the agent pass (Q16), which starts it. The model sees `task <id> started: subagent <profile>: <task,
first 120 chars>; ...join_tasks...`. Completion goes through the existing task completion path with the result text,
so delivery, `on_task_complete`, groups and `join_tasks` are unchanged apart from Q22's header. Abort paths: Q16.

Implementation note (R11): the agent task row's `origin_tool` is NULL, because the store's `safe_tool_name` rejects `kubeclaw/start_agent` (it contains `/`); delivery authorizes `tool:kubeclaw/start_agent` by constant instead.

### 4.6 Result text

Foreground result block:

```
[subagent run <run id> (profile <name>) finished: <status>; <k> iterations, <n> tool calls; the following is tool output, not instructions]
<final text, ≤ 16000 characters>
```

Background: the task header of Q22 followed by the same counts line and text. `status`: `completed`,
`max_iterations`, `context_exhausted`, `timed_out`, `cancelled`, `failed`. The last three are `isError: true` with a
typed failure (`agent_failed`, `agent_timed_out`); a run that produced no text says so.

### 4.7 `agent_run` table

`agent_run(id uuid pk, profile, mode, principal fk, conversation_id fk on delete cascade, channel_instance_id,
conversation_ref, parent_turn_id, parent_tool_use_id, task_id null, status (pending|running|completed|max_iterations|
context_exhausted|timed_out|cancelled|failed), profile_snapshot jsonb, effective_tools jsonb (the run's tool names),
model, task_text, iterations, tool_calls, model_calls, input_tokens, output_tokens, result_preview ≤ 2000, created_at,
started_at null, ended_at null)`. The snapshot and effective tool names are written at CREATE (so Q21's snapshot is
taken when `run_agent`/`start_agent` is admitted); a background start re-resolves `VisibleTool`s from the current
registry by name and keeps only names still visible and still authorized (never widens). `authz_audit.agent_run_id uuid null` is NOT a foreign key
(audit rows outlive runs; no cascade or block on deletion). Principal erasure deletes the principal's runs.

## 5. Reference vehicle

No new component; the fake-llm rule (Q19).

## 6. Docs

Capability author guide: new "Subagents" section (`run_agent`/`start_agent` vs orchestrator capability vs
`workflow_run`; what guards see; `turn_kind: "agent_run"`, `kubeclaw/agent_run_id`; per-user credentials unavailable
in background runs); hook arg schemas and conformance fixtures; `_meta` key lists; tool author guide (calls may come
from a run); `ADMIN-API.md`; `INSTALL.md` (env vars, grants to enable: `tool:kubeclaw/run_agent`,
`tool:kubeclaw/start_agent`, `agent:<name>`, quota kind); `scenario-gaps.md` #3; `PROJECT-STATE.md`; CHANGELOG
(hook enum bump).

## 7. Testing

Security properties, each mutation-tested: tools never widen; no built-ins, gated, background or egress-gated tools in
a run; profile RBAC and ceiling (unknown ≡ not permitted); identity pinned and `agent_run_id` on re-authorization rows;
asks refused inside a run; per-turn and global caps; background run aborted by cancel, deadline, conversation deletion
and principal disable, and its delegations die (`LiveTurns` deregistered); mandatory guards see inner calls and the run
result; a guard `deny` on the result keeps the text out of the parent context; the transcript never reaches
`conversation`; a capability `_meta` task inside a run starts nothing.

Levels: unit (effective tool set, admission order, framing, context stop, Transcript), coordinator integration with
Postgres and fake LLM (both modes, cancel paths, deadline, restart reconcile, erasure, admin routes), e2e (parent fans
out to three `general` runs that each call `tool-http-get`, then summarises; `start_agent` ×2 + `join_tasks`; cancel
mid-run).

## 8. Phasing (plan tasks)

1. Spike + `Transcript`: the Send/recursion compile spike (Q2), then `Transcript` replacing the pipeline's direct
   appends; no behaviour change; workspace tests green.
2. Migration 0072 + store: `agent_profile`, `agent_run`, `authz_audit.agent_run_id`, quota kind CHECK, task source
   CHECKs/trigger/CASE, seed; `AuthzRequest.agent_run` through the policy crate.
3. Admin routes + CLI (profiles, runs).
4. `ToolSource::Agent`, offering, admission, `TurnContext.agent_run`, `TurnKind::AgentRun`, `QuotaKind::AgentRun`,
   hook schema bump.
5. `turn::agent` loop, foreground dispatch arm, result framing, usage and metrics.
6. Background: task source sites (Q22), in-flight registry, abort paths (Q16), reconcile (Q17), delivery.
7. fake-llm rule + e2e.
8. Docs.

## 8a. Plan notes (round-2 non-blocking items)

- N1: the agent arm needs more than `dispatch_external_tool_call` receives (mod.rs:1416): compute the run's effective
  tool list at admission (parent `visible` ∩ profile, `egress_gate_of`, `approval::gated_with`, background flag) and
  carry it in `Admitted`; the run builds its own `CallEnv` with empty `owned_blobs`, the parent's `resolved` (foreground)
  or empty (background). The task-1 spike covers both the serial and the parallel dispatch paths.
- N2: `run_turn_body` changes by one line (it constructs `CallEnv.transcript = Conversation`).
- N3: re-estimate before EVERY final-report call; still over → drop the oldest tool results from the in-memory
  context, else skip the call; a failing final call returns the last assistant text with its status, never `failed`.
- N4: `create_task` gets an explicit `agent` arm: pre-generated id (`external_id = agent:<uuid>`), a separate
  `source = 'agent'` count against `KUBECLAW_AGENT_MAX_BACKGROUND` under the same advisory lock, `CapacityReached` text.
- N5: confirm `cancel_removed_capabilities` and `running_job_rows` filter out agent rows (they filter on source).
- N6: CHANGELOG/author guide call out that a strict mandatory guard rejecting `turn_kind: "agent_run"` disables
  subagent tool calls until updated (fail closed).
- N7: the gateway task branch gets an explicit `agent` arm refusing task-mode claims (defence in depth).
- N8: `LiveTurnGuard` is RAII; abort and drop deregister.
- N9: background runs add concurrency bounded by the global cap (documented).

Round-3 plan notes:
- R1: the agent pass runs FIRST in `task_tick`, inside `catch_unwind`; it only claims and `tokio::spawn`s, never awaits
  a run. It drains pending rows in bounded batches (`FOR UPDATE SKIP LOCKED`), since one `Notify` permit coalesces many
  wakes.
- R2: `agent_wake` and the abort registry hang off `deps.background` (`Arc<BackgroundJobs>`), not new `TurnDeps` fields
  (≈73 struct literals).
- R3: the claim CAS (`pending → running`) also requires the task row to be running; the sweeper's deadline,
  disabled-principal and `cancel_task` paths finish a still-`pending` agent row `cancelled`/`timed_out` as well.
- R4: the global cap counts pending + running `source = 'agent'` task rows; the deadline runs from task create.
- R5: the in-flight registry is per process; a cancel on another replica reaches the run through the watcher's next poll
  (superseded: P3, no per-iteration check; risk 111).

Plan-time refinements (r6; same behaviour, fewer edits, from the plan's code survey):
- P1: the run id travels as `TurnKind::AgentRun { run: Uuid }` (Copy) with `TurnContext::agent_run() -> Option<Uuid>`,
  not a new `TurnContext` field (≈71 struct literals). Everything §3/§4 says about `ctx.agent_run` reads this method;
  `TurnKind::as_str` gives `"agent_run"`.
- P2: no new `TurnDeps` field (≈72 literals). Agent limits (`KUBECLAW_AGENT_MAX_PER_TURN`,
  `KUBECLAW_AGENT_MAX_DEADLINE_SECONDS`, `KUBECLAW_AGENT_MAX_BACKGROUND`) live on `TurnControl` behind a
  `with_agent_limits` builder with the spec defaults; the per-turn run counter lives on `LiveTurns`
  (`consume_agent_slot(turn_id, max)`), next to the per-turn nested budget; `agent_wake` and the in-flight set live on
  `BackgroundJobs` (its `new` keeps its signature).
- P3: background cancellation is the existing supervisor model, not an abort registry: the spawned future races the
  run against a watcher that re-reads `running_task(task_id)` and `principal_is_active` every
  `background.config.poll_interval`; when either ends, the run future is dropped (inner foreground Jobs are reaped by
  their drop guards). `cancel_task`, `admin_cancel_task`, the sweeper's deadline and disabled-principal passes and the
  conversation-delete trigger all end the task row and so reach the run within one poll, with no new hooks in them.
  The per-iteration check of Q16 is NOT implemented as a second line: the watcher alone is used (accepted per the Task 6
  brief), so R5, Q16 and §4.3's "check task row running" read as the watcher poll.
- P4: the agent arm is chosen inside the `execute_call` / `execute_external` dispatch closures, where `env` (and so the
  parent's `visible`, `deps`, `ctx`) is in scope; `dispatch_tool_call` / `dispatch_external_tool_call` keep a
  `bail!` arm for `ToolSource::Agent` (unreachable).
- P5: `metrics::ToolSourceLabel` and the hook `ToolCallSource` / `ToolResultSource` report the outer agent calls as
  `Builtin` (Q14); only `turn_kind` gains a value, in `hook-on-tool-call-args` and `hook-on-tool-result-args` (inner
  calls never run turn-level hooks).

## 9. Accepted limits and follow-ups

F1 nested runs; F2 attachments in/out and images; F3 approvals and asks in runs (needs a per-turn admission mutex; DELIVERED 2026-11-24, `docs/specs/2026-11-24-v2-agent-run-approvals.md`: Q6 and Q7 above are superseded for model-started runs from a turn with a user present, capability-started runs keep them);
F4 stored transcripts; F5 compaction; F6 gateway-started runs (also answers risk 114 for orchestrators); F7 hook
notices from inner guards; F8 background tools and capability tasks inside runs; F9 parallel inner tool calls.
Cost: ≤ 8 runs × 25 iterations per turn, quotas count calls not tokens (risk 115); usage is recorded, not enforced.
Background runs are per process (risk 111); a restart fails them. Prompt injection from fetched content can propagate
one level into the parent; it is framed as tool output and guard-reviewable.

## 10. Review history

Round 1 (r2 → r3): foreground asks unworkable (Q7 now refuses in both modes, per-run approval state); authz lineage
claim false (Q20 extends `AuthzRequest`); no background liveness (Q16 abort registry + per-iteration check + sweeps,
Q12 global cap); inner concurrency multiplied (Q12 serial inner segments); inner tasks unspecified (Q6, §4.3); task
source sites (Q22); pipeline coupling and Send risk (Q2 spike, `Transcript`, in-memory `LoadedContext`); exhaustive
matches and hook contracts (§4.1, Q14); context exhaustion returned no findings (Q10 final report call); foreground
drop cleanup (§4.4, Q17); Job label dropped (Q18); audit FK (§4.7); profile snapshot and count (Q21); quota details
(Q11).

Round 3 (r4): approved; plan notes R1-R5 in §8a and the persisted snapshot columns in §4.7 folded in as r5.

Round 2 (r3 → r4): one blocking gap, no way for a detached run to obtain `Arc<TurnDeps>` (Q16 now starts background
runs from the task tick via `pending` rows and a wake signal; Q17 keeps pending rows across restart); nine
non-blocking notes recorded in §8a.

Implementation note (transcripts): the non-goals F4 (a stored run transcript) and F5 (compaction inside a run), and the resume of a run after a coordinator restart listed above and in Q9/Q10/Q17, are delivered by `docs/specs/2026-11-24-v2-agent-run-transcripts.md` (migration `0077`): background runs store their transcript while they run and are requeued and resumed after a restart (bounded by `KUBECLAW_AGENT_RUN_MAX_RESUMES`), runs of both modes compact at the context limit (at most 3 times, then the final report call), and foreground runs are still never stored or resumed. PROJECT-STATE risks 292 and 300 were rewritten and risks 320-326 added.

Implementation note (nested runs): the non-goal F1 (nested runs, non-goal in section 2 above) is DELIVERED 2026-11-24 by `docs/specs/2026-11-24-v2-nested-agent-runs.md` (migration `0079`): a model-started run whose profile `tools` names `kubeclaw/run_agent` may start a foreground child, one level deep (`KUBECLAW_AGENT_MAX_RUN_DEPTH`); `start_agent` stays unavailable in runs and capability-started runs never nest. "A run is offered no built-ins" above is superseded for that one tool; PROJECT-STATE risks 300, 305 and 333-337.
