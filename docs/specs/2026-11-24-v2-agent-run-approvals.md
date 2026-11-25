# v2 subagent runs: approvals inside runs and parked background runs

Status: approved r5 (auto-develop; 3 coherence rounds, then the user chose one focused check, which passed: coherent, notes applied). Follows cycles 5-6 (`docs/specs/2026-11-23-v2-agent-run-leases.md`,
`docs/specs/2026-11-24-v2-agent-run-transcripts.md`). Delivers F3 of `docs/specs/2026-11-21-v2-subagents.md` (non-goal
:47, Q6, Q7) and narrows PROJECT-STATE risk 300; builds on structured approvals
(`docs/specs/2026-11-20-v2-structured-approvals.md`, D6, D7, D11-D13, D17).

## 1. Request

User, verbatim: "Deliver all items in the suggested order"; item 7: "Approvals inside runs, including parking background
runs on the approvals API". Programme constraints: the security model (identity pinned; only the turn's own principal
approves; an operator may deny, never approve; the credential that runs tool calls never decides them), existing
patterns, YAGNI.

## 2. Today (facts)

- A run's tool list drops every statically gated tool (`effective_tools`, `turn/agent/mod.rs:214-243`); a guard `ask`
  inside a run is refused by `approval_gate` with `Refusal::NoUser` ("This tool requires approval but no user is present
  to approve it.", `turn/mod.rs:824-826`) because the inner context is `TurnKind::AgentRun`.
- Approvals: `approval_request` rows (0070/0071; arguments never stored, only `arguments_sha256`); in-memory
  `ApprovalRegistry` with a oneshot per entry, ONE entry per `(channel_instance, conversation_ref)` slot (a second is a
  `Collision` → `PromptFailed`); the gate registers, delivers the prompt to the turn's channel, inserts the row, waits on
  the oneshot or the deadline (`KUBECLAW_APPROVAL_TIMEOUT_SECONDS` default 120, 10..=3600). Deciders: the owner via
  `/v1/approvals` (session or `kcak_` key with `approvals:true`) or the channel (`/approve CODE`); an operator with
  `admin:approvals` may deny only. Arguments are served by `GET /v1/approvals/:id` from the registry while pending. SSE
  `GET /v1/approvals/events` is a process-local broadcast. Approvals are not durable: `sweep_on_start` cancels every
  pending row (`coordinator_restart`).
- Statically gated tools are barriers in a parallel schedule; asked calls are not (`tools.rs:215-233`).
- A foreground run inherits the parent's principal, channel, conversation, turn id and native identity; its deadline is
  the profile timeout (≤ 600 s). A background run has a fresh, channel-unbound turn id, no native identity; its row
  statuses have no waiting state; only `running` rows are leased/renewed/recovered; `pending` rows are claimed at once.
- Gateway-started (capability) runs are foreground and exclude gated tools (gateway-agent-runs G9).
- kc-approval-ui renders `source` (capability / registry / agent+profile; unknown kinds degrade safely), rationale,
  conversation, channel, reasons, digest; it reads no run fields.
- Highest migration 0077, highest risk 326.

## 3. Decision log

| # | Question | Options | Chosen | Why | Conf. |
|---|---|---|---|---|---|
| P1 | Which runs may use gated tools and `ask`? | (a) none (today); (b) foreground only; (c) foreground and background | (c), except capability-started runs (gateway G9 stays) and foreground runs whose parent turn has no user present (parent kind not `Inbound`) | The request names both; no user, no approval | high |
| P2 | Tool list | (a) keep stripping; (b) keep gated tools where an approval is reachable | (b): `effective_tools` keeps `approval::gated` tools (and egress-gated `requires_approval` tools) when an approval is reachable: a background run (P6), or a foreground run whose parent has `user_present` (P3); decided at admission from the parent's kind and stored in `effective_tools` as today (re-evaluation at a background restart narrows only). Capability-started runs, foreground runs without `user_present`, and BACKGROUND runs started from a turn without `user_present` keep today's stripped list (P1). | Without the tool the path is unreachable; least privilege stays the profile + grants | high |
| P3 | Foreground approval | — | The inner call goes through the SAME `approval_gate` with the parent's channel slot, turn id and native identity. The inner context gains `user_present: bool` = `parent.kind == Inbound && parent.started_via.is_none()` (capability-started runs use an `Inbound` kind with `started_via`, and have no user); the gate's `NoUser` check reads it for `AgentRun` contexts instead of the kind. The gate takes a deadline = min(approval timeout, the run's deadline). What the model sees is unchanged (`Refusal::text`); if the run deadline fires first, the dropped gate resolves the row `turn_cancelled` (as a cancelled turn does today). | Reuses the audited path | high |
| P4 | One slot per conversation | (a) keep Collision; (b) per-turn approval mutex | (b): `LiveTurns` gains one async mutex per turn id; the gate acquires it before `register` and drops it when the gate returns (the entry is already removed on decision). Admission is serial within a turn's own batches, so a turn's own calls never contend; the contention the mutex resolves is between concurrent foreground runs of one parent, and a parent call asked while an Agent call of the same turn is executing (Agent calls run in the parallel stream) — both `Collision`/`PromptFailed` today; tests that pinned that collision are updated. A turn not in `LiveTurns` fails closed (`PromptFailed`). Admission, including the mutex and approval waits, happens before `execute_with` takes the inner permit (true today); the stale D8 comment in run.rs about gated tools is corrected. A different turn on the same slot still collides. | The F3 prerequisite; no permit is held while waiting | high |
| P5 | How a background request reaches the user | (a) channel prompt; (b) the approvals API only | (b): the background turn id is bound to no channel session, so no prompt is delivered; the request appears on `/v1/approvals`, its SSE stream and kc-approval-ui for the owner. A user with no UI or key never sees it: it expires and the model gets the expiry text. Documented; a channel notice was the follow-up, now done: `docs/specs/2026-11-25-v2-parked-approval-notices.md`. | "on the approvals API"; no new channel path | medium |
| P6 | Parking | (a) hold a process task; (b) park durably | (b). When a BACKGROUND run's call needs approval (these refusals apply to background runs only; a foreground run waits in the turn's prompt) (gate decision computed exactly as for a main turn: guards, rewrite, `canonical_args`, `arguments_sha256`, `approval_max_args_bytes`, reasons): if the run is not persisting or not resumable (cycle 6 T5), or the principal is the anonymous principal (whose approvals nobody can decide), the call is refused with "This tool needs approval, but this run cannot wait for one." and nothing parks. Otherwise (rule): after a park, no NEW admission starts in the batch — every later call of the batch, in any segment, gets the result "Not run: an earlier call in this step is waiting for approval. Call it again later."; calls already admitted and in flight finish. Plumbing per P15. Then ONE owner/execution-conditional transaction: inserts the `approval_request` row (`agent_run_id`, `parked = true`, `expires_at`, digest, reasons, rewritten_by, source, rationale), stores `agent_run.parked_call` JSONB `{approval_id, tool_use_id, tool, canonical_args, arguments_sha256, reasons, rewritten_by}`, `approvals + 1`, and sets the run `waiting` with owner and lease NULL. The process task then ends without writing (its background concurrency slot is released). `waiting` is non-terminal everywhere (`RunStatus::is_terminal`, every `NOT IN ('pending','running')` list, `set_result_preview`); a waiting row is never leased, renewed, claimed or recovered. | Nothing waits in memory; survives restarts; the stored decision is exactly what the gate computed | medium |
| P7 | One approval per park | (a) several; (b) one | (b): the first call of a batch that needs approval parks; by the P6 rule every later call of that batch gets the "Not run" text (whether or not it needs approval). | One decision per resume | medium |
| P8 | Deciding a parked approval | — | Routing: the API route tries the registry (`decide_by_id`); on `NotFound` it calls `decide_parked`, which maps directly to 200/404/409 (`arguments_mismatch`) and emits SSE `Resolved` itself; the admin deny route is wired the same way. `decide_parked` is built on `insert_approval_audit_in` and a transactional variant of `resolve_with_audit` (audit first, rollback on 0 rows), getting `agent_run_id` via `RETURNING`. Parked listing filters `state='pending' AND expires_at > now()`. Same API and deciders (owner via `/v1/approvals/:id/decision` with `arguments_sha256`; operator deny via `/admin/approvals`; D17 unchanged). `list`, `GET /:id` and `decide` read the registry AND stored rows with `parked = true AND state = 'pending'`; `row_view` never stale-closes a parked row; the SSE snapshot on connect is built from that same list (the source of truth after a restart). `GET /:id` serves `parked_call.canonical_args` (owner only, while pending). A parked decision is ONE transaction: `UPDATE approval_request SET state, resolution, decided_at WHERE id AND parked AND state='pending' AND expires_at > now() AND arguments_sha256 = $digest AND (principal = $caller OR $operator_deny)`, the audit row (D6), and `UPDATE agent_run SET status='pending' WHERE id = agent_run_id AND status='waiting' AND parked_call->>'approval_id' = $id`; if either touches 0 rows the transaction rolls back (404/409). Expiry and task-end use the same `state='pending'` / `status='waiting'` predicates, so exactly one of decision, expiry and task end wins. SSE `created`/`resolved` are emitted by the process that parks/decides — correct only under D7's single replica (stated in INSTALL). | One linearization point per request (the row), no stranded audit | high |
| P9 | Expiry, task end, restart, erasure | — | `expires_at = min(now + KUBECLAW_AGENT_RUN_APPROVAL_SECONDS, task.deadline_at)`; new variable (default 3600, 60..=86400) because `KUBECLAW_APPROVAL_TIMEOUT_SECONDS` (10..=3600, default 120) is sized for a user present in the turn. The agent pass expires parked rows past `expires_at` (`expired`/`timeout`; run → `pending`). A task that ends while waiting ends the run (`finish_pending_of_ended_tasks` covers `waiting`) and cancels the request (`turn_cancelled`) in the same transaction. `sweep_on_start` skips `parked = true` rows only (foreground in-run requests are registry-backed and are swept as today). Erasure: the conversation/principal erase transaction cancels pending parked requests of the erased runs explicitly (the FK is `ON DELETE SET NULL`). | Interactive and offline waits differ; the deadline bounds everything | medium |
| P10 | Resuming after a decision, at most once | — | Cycle 6 resume (re-admission, counters, history). The parked `tool_use_id` is not closed with the restart text. Approved: the call is re-admitted against CURRENT state (authorization, guards, rewrite); if the recomputed (tool, `arguments_sha256`, reasons, rewritten_by) equals `parked_call`, the gate consumes the pre-approval, otherwise the call needs a new approval (parks again, counts against P11). The resume step is P16. Before dispatch, an owner/execution-conditional write (`write_counts` pattern, also `parked_call->>'approval_id' = $id`) clears `parked_call` (consumed); a crash after it means the next resume closes the call with cycle 6's "may or may not have completed" text, so an approved call runs at most once. Denied/expired/cancelled: the result is the existing `Refusal::text`; the per-run declined set is rebuilt at every start from this run's decided requests (`agent_run_id`, state denied/expired); `ApprovalKey` gains a digest-keyed form `(tool, arguments_sha256)` (and tool-only when the stored reasons are static gates) used by both live and rebuilt entries, so an identical repeat is refused (`repeat_declined`) across resumes. A park does not consume a resume. | Exact binding, no stale authority, no double execution | medium |
| P11 | Bounding parks | — | At most `MAX_RUN_APPROVALS` = 10 parks per BACKGROUND run (`approvals` counter; a foreground run waits in place and is not capped); beyond it: "This run has asked for approval too many times." A waiting run keeps its task `running` (it counts as a running task for any per-principal task limits, documented). | No spamming | high |
| P12 | Labels, audit, UI | — | `approval_request` gains nullable `agent_run_id` (FK ON DELETE SET NULL; set for foreground and background in-run requests) and `parked BOOLEAN NOT NULL DEFAULT false` (the durability discriminator); no column on agent_run beyond `parked_call` and `approvals`. `ApprovalView` gains `agent_run: {id, profile, mode}` and `parked`. `insert_approval_audit` passes the run id. kc-approval-ui renders "inside subagent run <profile> (background|foreground)" and, for parked requests, that the run is waiting. | Users know where a request comes from | high |
| P13 | Metrics, admin | — | `kubeclaw_agent_run_approvals_total{profile,mode,outcome}` (approved, denied, expired, cancelled, refused); the admin run view (`GET /admin/agent-runs/:id`) shows `status`, `approvals` (the count of parks), `approval_reachable` and `pending_approval_id` (the id only, from `parked_call->>'approval_id'` of a `waiting` run), never `parked_call` contents or any `tool_use.input`. | Observability without content | high |
| P14 | Privacy | — | `parked_call.canonical_args` is content at rest for the park's lifetime (≤ task deadline), deleted when the run ends (cycle 6 transcript deletion and `finish` clear it), erased with the conversation/principal; served only to the owner while pending. | Same trust as the transcript | high |

| P15 | Park plumbing | — | A `Parked` outcome is carried through `approval_gate` → `admit_tool_call` → `Prepared` → `CallDone`; `settle` appends no result row for it. `CallEnv` gains a per-batch `&std::sync::Mutex<Option<ParkedCall>>` (Send + Sync; `CallEnv` stays `Copy`), shared by both segment drivers; `admit_call` checks it FIRST (before quota consumption and guards); the gate sets it only if empty (compare-and-set under the mutex), so of two concurrent asked calls in a parallel segment exactly one parks and the other returns "Not run"; once set every later admission in the batch returns the "Not run" result with nothing consumed. The gate gets an explicit input `Disposition { Wait, Park(&slot), Refuse }` computed in `drive` from the mode, `user_present`, persisting/resumable and the anonymous-principal check, plus an optional pre-approval `(tool, arguments_sha256, reasons, rewritten_by)` for the P16 step; `Wait` is foreground with a user, `Park` is background, `Refuse` gives today's `NoUser` / the P6 texts. `drive`'s outcome (`RunOutcome`) gains `parked: Option<ParkOutcome>` carrying the batch rows from `batch_at` (role, content, prompt tokens), `next_seq`, the `ParkedCall` and the counts; `drive` skips its post-batch `persist_from` in that case (the park transaction writes the rows). After the batch, `drive` returns a `Parked` run outcome; `execute` in task/agent.rs gets an `Ended::Parked` arm that runs the park transaction (P6) and settles the guard WITHOUT finishing the row or completing the task; a fenced park transaction stops like a fencing cancel; any other error ends the run through `end_failed` (the armed guard), like a failed completion. The park transaction also locks the task row `FOR UPDATE` first (lock order task → agent_run, as `complete_run`) and parks only if the task is `running` with `deadline_at > now()`; otherwise it ends the run as `complete_run` would. Foreground runs never park (the gate waits in place). | The existing types cannot express "parked" | high |
| P16 | Resume step for a decided parked call | — | `Background` carries the row's `parked_call` and its request's decided state. `load_resumed` does not close the parked `tool_use_id` as an orphan. Before the first model call of the loop, a "parked call step" builds a one-call `CallEnv` (its own batch number, `group_size` 1) and: approved → admit with the pre-approval (P10 comparison) → consume write → `execute_call` → `settle` → `persist_from`; denied/expired/cancelled → ONE owner/execution-conditional store call appends the `Refusal::text` result row AND clears `parked_call` (`append_transcript` gains an optional `clear_parked: approval_id`), so a crash cannot duplicate the result. A re-park in this step (digest or reasons changed at resume) returns a `Parked` outcome from the step itself and goes through the same park transaction (P6), replacing the old `parked_call`; the step also skips if a result row for that `tool_use_id` is already stored. `tool_calls` already counted the parked call at its first dispatch, so the step adds nothing; re-admission charges the `ToolInvocation` quota again (accepted: the call is admitted again on current state). The tool_result rows of that step follow the stored partial batch, so `wire_role` merges them into the same user turn. | Cycle 6 resume only closes orphans and starts at a model call | high |

| P17 | Execution number across parks | — | Cycle 6 sets `execution = resume_count` at claim; a park → decision → claim does not bump `resume_count`, so the number would repeat. The claim sets `execution = resume_count + approvals` instead (each requeue bumps `resume_count`, each park bumps `approvals`), so every claim of a run gets a distinct number and runs without parks keep cycle 6's values. `approvals` is written only by the park transaction (never by `write_counts` from memory) and loaded from the row at claim; the `RunRow.execution` comment is updated. | T14 fencing must stay per execution | high |

## 4. Design

- **Migration 0078:** agent_run status CHECK gains `waiting`; agent_run `approvals INT NOT NULL DEFAULT 0`, `parked_call JSONB`;
  approval_request `agent_run_id UUID REFERENCES agent_run(id) ON DELETE SET NULL`, `parked BOOLEAN NOT NULL DEFAULT false`;
  index on approval_request(agent_run_id) and a partial index WHERE parked AND state='pending'.
- **Store:** `park_run(conn, run, owner, execution, approval, counts)`; `decide_parked(approval, decision, decider)`
  (one tx: request, audit, run waiting→pending); `expire_parked(now)`; `waiting` in `finish_pending_of_ended_tasks`;
  `sweep_on_start` excludes `parked` rows; `consume_parked_call`; parked rows in list/get; erasure cancels parked requests.
- **Coordinator:** `effective_tools` keeps gated tools for model-started runs; `LiveTurns` approval mutex; the gate's
  foreground path unchanged otherwise; the background path parks (P6/P7/P11); decision routing in `decide_by_id` for
  parked rows; resume with pre-approval (P10); agent-pass expiry; config `KUBECLAW_AGENT_RUN_APPROVAL_SECONDS`; metrics.
- **kc-approval-ui:** render `agent_run` (P12).
- **Docs:** INSTALL (approvals in runs, parked runs, the env var, how users are told), PROJECT-STATE (risk 300 rewritten;
  residual risks from 327: background approvals reach no channel; arguments of a parked call stay at rest in the
  transcript until decided; a grant revoked during a park refuses the call at resume; the per-turn mutex serializes
  approvals within a turn), CHANGELOG, specs notes.

## 5. Testing

- **Store:** park is owner/execution-conditional; decide moves request + run in one tx (approved, denied; foreign
  principal refused; stale digest 409 at the API layer); expiry; task end ends waiting rows and cancels requests;
  `sweep_on_start` keeps run approvals; erasure cascades; `claim_pending` never takes `waiting`.
- **Coordinator:** foreground gated call approved via the channel and via the API, denied, expired (run deadline
  shorter than approval timeout); parallel inner asked calls queue on the mutex (no Collision); a non-Inbound parent
  refuses; background: park → decide approve → resume → tool runs exactly once with the approved args; deny → refusal
  text in the transcript and repeat refused; expiry; task cancelled while waiting; restart while waiting (request
  survives and is listed; decision after restart resumes); crash after the consume write (call not re-run); crash after the refusal append (no duplicate result); the park transaction when the task ended meanwhile; the execution number after a park; a rewrite or guard change at resume (re-park); a decision racing expiry and task end (exactly one wins); an unpersisted run refuses instead of parking; serial calls after the parked one are not run; declines survive a resume; two calls needing approval in one batch (second refused); park cap; grant
  revoked during the park; capability-started runs still exclude gated tools; metrics.
- **e2e:** a background run with a gated registry tool parks; the test decides through `/v1/approvals`; the run
  completes; a coordinator restart during the park does not lose it. Foreground: a gated tool inside a run approved on
  the http channel. kc-approval-ui: render test for `agent_run`.

## 6. Round notes

Round 1 (r1 → r2, coherent: false): C1 `parked` discriminator (foreground in-run rows swept as before), explicit erase
cancel → P9/P12; C2 digest/args computed by the gate path and stored in `parked_call`, a changed digest at resume
re-parks → P6/P10; C3 consume write before dispatch, at most once → P10; C4 conditional SQL, exactly-one-wins → P8;
C5 parked rows in list/get/decide/SSE snapshot → P8; C6 unpersisted runs refuse, batch sequencing, declines rebuilt
from stored requests → P6/P10; C7 `user_present` flag and gate deadline → P2/P3; C8 main-turn behaviour change,
fail-closed, permit order → P4; C9 `waiting` non-terminal everywhere, concurrency slot released → P6/P11; C10-C12
wording, new env justified, `parked_approval` dropped, D7 note, privacy → P5/P9/P12/P13/P14.
Round 2 (r2 → r3, coherent: false): C1 resume step that executes the parked call → P16; C2 `Parked` through gate/Prepared/
CallDone, per-batch cell, one rule (no new admission after a park), `Ended::Parked`, batch append inside the park
transaction → P6/P15; C3 digest-keyed declined set → P10; C4 `user_present` excludes capability-started runs → P3;
C5 decision routing and SQL → P8; C6 mutex wording, drop on return, permit order confirmed → P4; C7 anonymous principal
refuses → P6.
Round 3 (r3 → r4, coherent: false, close): C1 a `Mutex` cell (Send), checked first in `admit_call` → P15; C2 the
refusal append clears `parked_call` atomically, the step skips an answered id → P16; C3 `RunOutcome.parked` carries the
rows, `next_seq`, the call and counts, no double persist, a non-fenced park error ends via `end_failed` → P15; C4 an
explicit `Disposition` gate input plus the pre-approval → P15; notes: P7 folded into the P6 rule; quota re-charged;
P3 deadline → `turn_cancelled`; park transaction locks the task; P2 background from a non-user turn keeps the
stripped list; execution number across parks → P17.
Focused check (r4 → r5, coherent: true): notes applied — compare-and-set park cell; re-park from the P16 step; `approvals` written only by the park transaction; execution comment.

Task 4 fix round: the store's erase paths (`conversation::erase`, `erase_by_id`, `erase_principal_rows`) now return the parked approvals they
cancelled as `(id, run profile, run mode)` (the run row is gone afterwards, so the label travels with the id). Every coordinator call site of
an erase (channel `DeleteConversation`, the admin conversation erase, the user erase) announces each one after the commit: SSE `Resolved`
and the `cancelled` metric (`announce_erased_approvals`). The announcement is best effort; the SSE snapshot recovers. The expiry sweep
(`expire_parked_detailed`) skips a row that fails with a non-retryable error (logged), returns the rows it did resolve, and walks the
candidates in keyset pages so a failing row cannot starve the ones behind it (at most `limit` skips per call). A resume cross-checks the
stored `parked_call` against its request row (run, digest, principal, tool) and fails closed with the `Inconsistent` refusal on any mismatch.
