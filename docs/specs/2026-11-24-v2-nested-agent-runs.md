# v2 subagent runs: nested runs

Status: approved r4 (auto-develop; coherent at round 3, notes applied). Last item of the subagent follow-up programme; follows cycles 5-7
(`docs/specs/2026-11-23-v2-agent-run-leases.md`, `docs/specs/2026-11-24-v2-agent-run-transcripts.md`,
`docs/specs/2026-11-24-v2-agent-run-approvals.md`). Delivers F1 of `docs/specs/2026-11-21-v2-subagents.md` (non-goal :45)
and narrows PROJECT-STATE risks 300 and 305.

## 1. Request

User, verbatim: "Deliver all items in the suggested order"; item 8: "Nested runs". Programme constraints: the security
model (identity pinned; allow-only RBAC ceilings; least privilege; bounded fan-out), existing patterns, YAGNI.

## 2. Today (facts)

- A run is never offered `run_agent`/`start_agent`: `effective_tools` drops `Builtin | Agent` sources
  (`turn/agent/mod.rs:231`), `run_inner` filters them again (`run.rs:348`), `offer()` returns nothing inside a run
  (`mod.rs:315`). No admission check refuses `TurnKind::AgentRun`; the block is absence of the tool. The gateway refuses
  `POST /v1/agent-runs` under a run's delegation token ("subagent runs cannot start subagent runs",
  `gateway/agent_runs.rs:49,192`).
- A foreground run executes inline in its parent's call future with the parent's turn id (so it shares the turn's
  agent slots `KUBECLAW_AGENT_MAX_PER_TURN` = 8 and inner semaphore `KUBECLAW_TURN_TOOL_CONCURRENCY` = 4); the inner
  permit is taken in `execute_with` for every call of an `AgentRun` context (`turn/mod.rs:2340-2358`). Its deadline is
  `now + profile.timeout_seconds` (≤ 600), not bounded by any parent run's deadline. `agent_arm` is already boxed for
  recursion. A background run has its own live turn id, counters and `chain_depth`.
- Lineage: `parent_turn_id`, `parent_tool_use_id`, `task_id`, `started_by/via`; no `parent_run_id`. Delegation tokens
  carry one `agent_run` (the caller). `authz_audit.agent_run_id` is the run whose call it is.
- `user_present(ctx)` = `ctx.kind == Inbound && started_via.is_none()`; a run's inner context sets
  `user_present(parent)`, so a child of a run would get false. Background runs park; foreground runs wait or refuse.
- Profiles: `tools` JSONB (exact names, `"*"`, `"<cap>__*"`) selected over the parent's visible tools; `modes`;
  authorization of a profile is RBAC `agent:<name>` plus `tool:kubeclaw/run_agent` for the principal. No field lists
  callable profiles. `QuotaKind::AgentRun` is charged once per run.
- Highest migration 0078, highest risk 332.

## 3. Decision log

| # | Question | Options | Chosen | Why | Conf. |
|---|---|---|---|---|---|
| N1 | Which nesting? | (a) `run_agent` and `start_agent` inside runs; (b) `run_agent` (foreground child) only | (b): a run (foreground or background) may call `run_agent`; `start_agent` stays unavailable inside runs, and the gateway's capability-under-a-run refusal stays. | A background child's result has no way back into its parent run (it would need the parent to wait or park on another run); a foreground child returns its result as the parent's tool result, which every existing mechanism handles | high |
| N2 | Depth | (a) unbounded; (b) a configured maximum | (b): agent_run gains `run_depth INT NOT NULL DEFAULT 0 CHECK (run_depth >= 0)`; a top-level run is 0, a child is parent + 1. New `KUBECLAW_AGENT_MAX_RUN_DEPTH`, default 1 (a run may start runs; those may not), range 0..=1 (YAGNI: no use case for deeper chains; the variable leaves room); 0 restores today's behaviour. `run_agent` is offered to a run only while its `run_depth < max`. The caller's depth travels in the context: `TurnKind::AgentRun { run, user_present, depth }` (set by `inner_context` and `background_context` from the row), so admission needs no extra read. | Bounded recursion; operators can turn it off | high |
| N3 | Who may nest (least privilege) | (a) any profile; (b) explicit opt-in | (b): a run is offered `run_agent` only if its profile's `tools` list names `kubeclaw/run_agent` EXPLICITLY (`"*"` does not select built-ins, as today), the run is model-started (a capability-started run — `started_via` set — is never offered it, matching the gateway's refusal), and its depth is below the max. Plumbing: `TurnKind::AgentRun` gains `depth` (the run's OWN `run_depth`) and `nest: bool`, computed once when the run's context is built (`inner_context` for a foreground child, `background_context` from the row at every start): `nest` = the profile snapshot's `tools` names `kubeclaw/run_agent` (the tool's real name, `item_matches` is exact) AND the run is model-started (`started_via` is none) AND `depth < KUBECLAW_AGENT_MAX_RUN_DEPTH`. `offer()` keeps its early return for run contexts EXCEPT when `nest` is true: then it offers `run_agent` ONLY (never `start_agent`), with the same permitted-profile list as for a main turn (RBAC `agent:<name>` and `tool:kubeclaw/run_agent` for the principal, foreground-capable profiles). `effective_tools` takes a small `EffectiveRules { approval_reachable, nest }` struct and keeps an `Agent{Foreground}` source only when `nest`; `run_inner` keeps an `Agent{Foreground}` tool only if `adm.effective` names it. At a background restart `nest` is recomputed from the row against the CURRENT max, so lowering the max narrows (the stored list is intersected as today). The child's depth is the caller's `depth + 1`, stored as `run_depth`. The profile validation that warns "tools item matches no registered tool" exempts exactly `kubeclaw/run_agent` (not `kubeclaw/start_agent`). At a background start the profile snapshot is parsed BEFORE `background_context` is built (it needs the profile and the max). Every `TurnKind::AgentRun` construction (including test helpers and delegation tests) gains `depth`/`nest` (delegation contexts: the row's depth, `nest` false). `agent_run_limits` gains `max_run_depth`; `NewRun`/`RunRow`/the SELECT lists gain `run_depth` and `parent_run_id`. the principal still needs `tool:kubeclaw/run_agent` and `agent:<child>` (RBAC ceilings unchanged); the child profile must allow `foreground`. No per-profile list of callable profiles (RBAC governs; YAGNI). | Operators decide which profiles can fan out | high |
| N4 | Fan-out and resources | — | A child shares the turn it runs in: a foreground parent's turn (the root turn) or a background parent's own live turn. Every child takes an agent slot of that turn (`KUBECLAW_AGENT_MAX_PER_TURN`), so runs per LIVE turn stay bounded at every level; a background parent has its own live turn and slots, so the worst case is (background runs) × (slots per turn) children at depth 1 — documented as a residual risk, bounded by `KUBECLAW_AGENT_MAX_BACKGROUND` and the per-principal running-task cap; `QuotaKind::AgentRun` is charged per child. To avoid a permit deadlock (a parent holding an inner permit while its child needs one from the same semaphore), a `run_agent` call does NOT take an inner permit (keyed on the admitted tool's source being `Agent` in `execute_with`, after `admitted` is destructured; a root-turn `run_agent` already takes none); the child's own tool calls do, so D8 still caps concurrent inner tool calls per turn. | Bounded total work; no deadlock | high |
| N5 | Deadline | — | A child's deadline is min(now + child profile timeout, the parent run's deadline). The parent's deadline is plumbed: `CallEnv` gains `run_deadline: Option<Instant>` (set by `run`), read by `dispatch_foreground`. The parent's cancellation or deadline drops the child future (inline), whose row guard ends it `cancelled` as today. | Spec Q16's intent, now enforceable | high |
| N6 | Lineage | — | agent_run gains `parent_run_id UUID REFERENCES agent_run(id) ON DELETE SET NULL` (indexed) set for children; `parent_turn_id`/`parent_tool_use_id` as today (the turn and the parent run's tool_use_id). Delegation tokens keep ONE run id: the innermost run (the caller of the tool call). The admin run view shows `parent_run_id` and `run_depth` (no new list filter or CLI flag: YAGNI). Hooks, guards and approval labels see the innermost run only (accepted; the chain is in the table). `parent_tool_use_id` is not unique per turn (risk 301; no constraint relies on it). | The chain is reconstructible; audit stays per calling run | high |
| N7 | Identity and approvals | — | Identity is the parent's (principal, channel, conversation, native identity), as for any foreground run. `user_present(ctx)` becomes `match kind { Inbound => started_via.is_none(), AgentRun { user_present, .. } => user_present, _ => false }`, so a child of a foreground run with a user keeps it (the root turn's user can still answer), and a child of a background run (context `user_present: false`) has none — intentionally stricter than its parent, which can park while a foreground child cannot. So: child of a foreground run under an Inbound turn → approvals wait on the root turn's gate (P3/P4 of cycle 7, the per-turn mutex serializes); child of a background run → no user and cannot park (foreground) → gated tools stripped and asks refused `NoUser`. `approval_reachable` is stored per child from the same rule. | Cycle 7's rules extend without new cases | medium |
| N8 | Restarts, transcripts, parking | — | A child is a foreground run: never persisted, never resumed; a dead process fails it (recovery) like any foreground row. A background parent resuming after a crash finds its in-flight `run_agent` call closed with cycle 6's "may or may not have completed" text. A background parent parks only between batches (cycle 7 P6); a `run_agent` call already in flight finishes before the park. A child's result enters the parent's (persisted) transcript as its tool result, bounded like any tool result. | No new state machine | high |
| N9 | Metrics | — | No new family; `kubeclaw_agent_runs_total` etc. count children like any run. | YAGNI | medium |
| N10 | Prompting | — | A run offered `run_agent` sees the same tool description as the main turn; the run system prompt line "No user is present ..." is unchanged; the child's `task` and attachments follow cycle 2 rules (attachments passed only with `read_attachment`). | Reuse | high |

| N11 | No privilege amplification | — | A child's visible tools are the PARENT RUN's effective tools (minus `run_agent` at the max depth), intersected with the child profile: a child can never get a tool its parent run lacks, nor `start_agent`, nor gated tools its parent could not reach. Tested. | The security property of nesting | high |
| N12 | Background parent liveness | — | A background parent's lease heartbeat runs independently of its batch (cycle 5 registry), so a long inline child does not lapse the parent's lease; tested. | Cycle 5 interaction | high |

## 4. Design

- **Migration 0079:** agent_run `run_depth`, `parent_run_id` (+ index).
- **Store:** `NewRun` gains `run_depth`, `parent_run_id`; admin list filter `parent`; views.
- **Coordinator:** `effective_tools`/`offer`/`run_inner` admit `run_agent` inside a run when N2/N3 hold;
  `admit_core` computes depth = caller's `run_depth` + 1 (refuses above the max with a fixed text, defence in depth),
  sets `parent_run_id = ctx.agent_run()`, `user_present`/`approval_reachable` per N7; the child deadline per N5;
  `run_agent` calls skip the inner permit (N4); config `KUBECLAW_AGENT_MAX_RUN_DEPTH`.
- **Admin:** view fields.
- **Docs:** INSTALL (nested runs, the env var, opt-in via profile `tools`, limits, approvals in nested runs), PROJECT-STATE
  (risks 300 and 305 rewritten; residual risks from 333: per-turn slots are shared by every level; a child of a background
  run cannot use approval-gated tools; nested foreground results count against the parent's context), CHANGELOG, spec
  notes.

## 5. Testing

- **Store:** insert with depth/parent; parent deletion sets NULL; erasure cascades.
- **Coordinator:** a profile with `run_agent` in `tools` gets it in a run and starts a child; `"*"` alone does not;
  depth limit (max 1: grandchild not offered; max 0: never offered; admission refuses above max); the child's
  deadline ≤ the parent's; the parent cancelled → the child ends cancelled; slots shared (the 9th run in a turn refused);
  no permit deadlock (tool concurrency 1, two parallel nested `run_agent` calls complete); a child cannot see a tool its parent run lacks; a capability-started run is not offered `run_agent`; a depth-max child's stored effective list has no `run_agent` (and after a resume); a BACKGROUND parent is actually offered `run_agent` and starts a child; lowering the max narrows a resumed background run; profile validation does not warn about `run_agent`; a long child keeps a background parent's lease; lineage columns and token run id; approvals:
  a child of a foreground-with-user run waits on the ROOT turn's gate and is approved (cycle 7 run gate); a child of a background run refuses
  gated tools; a background parent crash with a child in flight (orphan closed, child failed); `start_agent` still absent
  in runs; gateway refusal unchanged.
- **e2e:** a profile with `run_agent` starts a nested run from a channel turn; the result flows back; the admin view of the child shows `parent_run_id` and `run_depth` 1.

## 6. Round notes

Round 1 (r1 → r2, coherent: false): C1 permit skip keyed on the agent tool, tested at concurrency 1 → N4; C2 the bound
is per live turn, worst case documented → N4; C3 parent deadline plumbed via `CallEnv` → N5; C4 depth in the context,
the decision at admission in `effective_tools`, validation exempts built-ins → N2/N3; C5 `user_present` reads
`AgentRun`, capability-started runs never nest → N3/N7; C6 range 0..=1, no list filter or CLI flag → N2/N6; C7 no
amplification (N11), risk 301 note, innermost-run labels, heartbeat independence (N12).
Round 2 (r2 → r3, coherent: false): C1 the tool's source inside a run: `offer()` offers `run_agent` only for `nest`
contexts, `effective_tools`/`run_inner` keep `Agent{Foreground}` only when `nest`/named → N3; C2 depth semantics (own
depth in the context, child = +1), an `EffectiveRules` struct, recomputed at restart → N2/N3; notes: background
child stricter than its parent (intentional), permit key after destructure, validation exempts `run_agent` only.
Round 3 (r3 → r4, coherent: true): notes applied — `kubeclaw/run_agent` naming; parse the snapshot before `background_context`; construction-site churn; limits and row fields; root-gate test.
