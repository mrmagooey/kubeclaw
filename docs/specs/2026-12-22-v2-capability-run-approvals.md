# v2 approvals for capability-started background agent runs (opt-in, parent-task denial memory, park visibility)

Amended by `docs/specs/2026-12-24-v2-security-fixes.md` (the approval gate): `kubeclaw/link_device` is gated by name, per call, and decidable by its owner only.

Status: implemented.
Builds on `docs/specs/2026-12-22-v2-capability-background-runs.md` (cited as "CBR": capability-started background runs, B1-B25),
`docs/specs/2026-11-24-v2-agent-run-approvals.md` (cited as "ARA": parking, P1-P17),
`docs/specs/2026-11-25-v2-parked-approval-notices.md` (channel notices of a parked request, A1-A12),
`docs/specs/2026-12-05-v2-delegated-access.md` (delegates, D6-D10) and `docs/specs/2026-12-11-v2-coordinator-ha.md` (rows are the truth; any replica
may act). It amends CBR B6 (point 4 and its file table), B14 and B17 (section 9). It narrows the exclusion that PROJECT-STATE risk 300 records
("capability-started runs ... keep the stripped list and the `no_user` refusal") for background runs only.

## 1. Request

The third-party porter's need, verbatim:

> "Extend the approval system so background runs started by capabilities can be parked: owner/principal attribution for each run; create approval
> records from a run/tool call with task and run IDs; surface them through /v1/approvals, channel prompts, and kc-approval-ui; support park/resume,
> timeout, cancellation, denial memory, and prompt-rate limits; define how approvals for a background task reach the originating user. Current
> approval objects are live-turn centric; this needs durable task/run scope."

The user's decisions on the three open questions, verbatim: "1. Opt-in, 2. Parent task, 3. Yes see the park". That is:

1. Approvals for capability runs are an operator opt-in per capability.
2. Denial memory is scoped to the parent task.
3. The engine sees the park: status `waiting` plus the approval id, never the arguments.

Project constraints that bind the design: identity is pinned from token claims and rows; only the run's principal approves, or a delegate; an operator
may deny but never approve; the credential that runs tool calls never decides them; follow existing patterns; YAGNI; fail closed; coordinator HA is
active/active and rows are the truth; no local paths or commit ids in docs.

## 2. Facts the design rests on (verified in the tree)

Where capability background runs are excluded today (exactly two sites)
- `turn/agent/mod.rs`, `admit_core`: `AdmitOrigin::CapabilityTask { via, run_id, .. }` builds `Detached { approvals: false, run_id, api_cap: false }`, and
  `approval_reachable` is then `d.approvals` (`let approval_reachable = match api { Some(d) => d.approvals, None => audit_via.is_none() && user_present(ctx) }`),
  which feeds `list_for(.., approval_reachable)` and `effective_tools(.., EffectiveRules { approval_reachable, nest })`.
- `turn/agent/capability_bg.rs`, `pending_run`: stores `approval_reachable: false` on the `NewRun`.
- Foreground capability runs (`AdmitOrigin::Capability`, `audit_via` is `Some`, so `approval_reachable` is false; `turn/agent/launcher.rs` builds the inner
  context with `started_via`) are a separate path and stay excluded (non-goal, section 12).

Everything downstream keys off the STORED flag
- `agent_run.approval_reachable` (migration 0078) is read from the row at every start (`task/agent.rs`, `execute`: `effective_tools(.., EffectiveRules {
  approval_reachable: row.approval_reachable, nest })` narrowed to the stored names; `SandboxOffer { approval_reachable: row.approval_reachable, .. }`) and is
  never recomputed. `effective_tools` keeps statically gated tools and egress-gated `requires_approval` tools only when it is true. `kubeclaw/sandbox_exec`
  is offered (`turn/sandbox.rs`, `offer_inner`) only when it is true, so an opt-in also lets a profile that lists it park on a sandbox command.
- With the flag true, the existing machinery already does: the park (`turn/mod.rs` `approval_gate` with `Disposition::Park`, `claim_park`, then
  `task/agent.rs` `park` and `store::agent_run::park_run`: one transaction writes the batch rows, the pending `approval_request` (`parked = true`,
  `agent_run_id`), `parked_call`, `approvals + 1`, the notice row, and sets the run `waiting`); the decision (`store::approval_request::decide_parked`,
  routed by `admin/approval_api.rs` `decide_parked_route`); the resume (`task/agent.rs` `load_resume_approvals`, `turn/agent/run.rs` `parked_step` and
  `approved_step`); the expiry (`approval_request::expire_parked_detailed`; `expires_at = min(now + KUBECLAW_AGENT_RUN_APPROVAL_SECONDS, task deadline)`);
  the task end (`agent_run::finish_pending_of_ended_tasks_detailed` ends `waiting` runs and cancels their requests and notices); the 0120 cascade; the caps
  (`MAX_RUN_APPROVALS` = 10 parks per run; the unique index `approval_request_parked_pending_run_uq`, one pending parked request per run).
- `Disposition` is computed by `disposition_of` (`turn/agent/run.rs`): a run with a sink and `approval_reachable` parks, unless the principal is anonymous or
  the run does not persist or is not resumable (`Refusal::CannotWait`) or it already parked `MAX_RUN_APPROVALS` times (`Refusal::TooManyApprovals`).

What does not exist today
- No cap on pending parked approvals per principal, per capability or per parent task, and no rate limit on prompts or notices. The only limiter near
  approvals is the failed `/approve` code limiter (`CodeLimiter`, A12).
- A repeat of a declined call is refused from `TurnApprovals::recorded(key)` with the TEXT of the first refusal and the audit reason `repeat_declined`
  written by `note_refusal` in `approval_gate`. At the time of the survey it had no state; the build added `Resolution::RepeatDeclined` and
  `Refusal::RepeatDeclined` (the variants a refused request row carries), though the in-turn repeat itself is still answered from memory.
- No `refused` approval state. `approval_request.state` allows `pending, approved, denied, expired, cancelled` (inline CHECK of migration 0070,
  default name `approval_request_state_check`; no later migration touches it) and `resolution` allows the eight values of migration 0103's
  `approval_request_resolution_check`.
- `ApprovalView` (`turn/approval.rs`) has `agent_run {id, profile, mode, api_key}`, `parked`, `announced` and `decided_by`, no `started_via` and no
  `parent_task`. The stored columns exist: `agent_run.started_via` (0075) and `task.parent_task_id` (0120); `task.external_id` is the capability's id for
  the parent, validated by `store::task::valid_external_id` (1..=128 bytes of `[A-Za-z0-9._:-]`).
- The gateway run view (`gateway/agent_runs_bg.rs`, `view_json`, from `run_view::base` and `agent_counters`) shows `status` (`waiting` passes through) and
  `approvals` (the stored flag) and `approval_count`, but no `pending_approval_id`; `?wait=` (`wait_for`) returns only on a terminal run. The admin run
  views already expose `pending_approval_id` (`store::agent_run::pending_approval_id`, from `parked_call->>'approval_id'` of a `waiting` run, the id only).
  The SDK `RunView` (`crates/capability-sdk/src/gateway.rs`) has no such field (it would land in `extra`).
- `render_parked_notice` (`turn/approval.rs`): "kubeclaw: A background task (profile `X`) is waiting for your approval to call `T`" followed by the arguments
  fingerprint, the UI link and `/deny CODE`. It never says who started the run. The notice goes to the run's conversation, which for a capability child is
  the parent task's conversation. `task/agent.rs` `park` writes no notice when the run's channel instance is the system API channel.
- The run id equals its own task id (`agent:<id>` external id), so "task and run IDs" means the run (`agent_run.id`) plus its parent task.
- Indexes the new queries use already exist: `task_parent_idx (parent_task_id)` (0120), `agent_run_task_idx (task_id) WHERE task_id IS NOT NULL` (0072),
  `approval_request_agent_run_idx (agent_run_id)` (0078), `approval_request_principal_created_idx (principal, created_at DESC, id DESC)` (0070).
- Five select shapes build an `ApprovalRow`: `approval_request::COLUMNS` with `FROM_JOINS` (used by `approval_live`), the inlined copies in `get`,
  `list_page` and `list_page_for`, and `PARKED_SELECT` (the pending parked lists). The delegated view `admin/delegated_approvals.rs::delegated_json` is an
  exhaustive destructure of `ApprovalView`; `admin/approval_api.rs::to_json` serialises it with serde for the owner, the admin and the SSE stream.
- `approval_event_created` and `approval_event_resolved` are DEFERRED constraint triggers (migration 0116) that write the `approval_event` log feeding the
  SSE stream and the wake signal; `approval_event_created` fires on every INSERT.
- kc-approval-ui is a separate repository (companion change, section 14).

## 3. Decision table (effective set, C1 to C17)

The latest version of each row wins. The implementation corrections of the round-3 review are folded into the rows they concern.

| # | Question | Chosen | Conf. |
|---|---|---|---|
| C1 | Where the opt-in lives | A field of the `uses.agents` object entry: `ScopedAgentUse { profile, tools: Option<Vec<String>>, approvals: bool (default false) }`. An object must carry `tools` and/or `approvals: true`. `tools` absent means no ceiling, the same as the bare name; `tools: []` stays invalid (1..=64 rule unchanged); a `{profile, approvals: false}` object without `tools` is refused (it says nothing). `approvals` must be a JSON boolean. Serialisation skips an absent `tools` and a false `approvals`; `AgentUse::ceiling()` returns `None` when `tools` is absent; new `AgentUse::approvals()`. It applies to background runs only (a foreground start ignores it). `uses.agents` is already the operator-reviewed grant (CBR B15), registered through `registry put`; no new admin surface. An old binary fails closed on the new key (`deny_unknown_fields`): roll every replica first, as for the ceiling. | high |
| C2 | When it is read | At START only (the live manifest at the gateway start), stored as `agent_run.approval_reachable`. Resume never recomputes it. Removing the opt-in does not affect in-flight runs (as the ceiling, CBR B15). | high |
| C3 | Who decides | Unchanged: the run's principal (the task's user) or a delegate holding `approvals_decide`; an operator may deny only. The capability has NO decide path: no gateway route, and its Task token is not accepted on any approval surface. | high |
| C4 | Engine visibility | The gateway run view adds `pending_approval_id` (uuid while `waiting`, else null); it already carries `approval_count` and `approvals`. `?wait=` keeps its contract (returns when terminal) and ALSO returns early on a TRANSITION into `waiting` during that wait. A run already `waiting` when the wait starts blocks as before (until terminal, a transition or the timeout), so existing loops never spin. After a decision: approve returns the run to `running` and `pending_approval_id` is null; deny or expire gives the model the refusal text and the run continues. The SDK `RunView` gains `pending_approval_id: Option<String>`. No arguments, no approval object. The guide and the porting checklist say: "GET the run first; if it is `waiting`, tell the user and then wait (a wait that starts on a waiting run blocks until it changes or times out)". A lost park race (C17) is never seen as `waiting`, only running to pending to running; the wait treats `pending` as non-terminal (it already is). | high |
| C5 | Attribution on approvals | `ApprovalView` gains `started_via` (string or null, from `agent_run.started_via`) and `parent_task` (`{id, external_id}` or null, via agent_run to task to parent task). Present on `/v1/approvals` (list, get, SSE), the admin approval views and the delegated views (allow-listed). Null for every non-capability approval. OpenAPI regenerated. | high |
| C6 | How the approval reaches the originating user | Existing paths, no new mechanism: the parked notice goes into the run's conversation (the parent task's conversation, where the user asked), plus `/v1/approvals` and its SSE stream, kc-approval-ui and delegates. The notice gains one sentence carrying ONLY the capability name from the stored, validated `started_via`: "It was started by capability `<name>`." The task's `external_id` is chosen by the capability, so it is NOT in channel text; it appears only as the structured field `parent_task.external_id`, rendered as plain text. If the parent's conversation is on the system API channel the existing skip applies (no notice; the owner decides on `/v1/approvals`). The capability's instructions drive the run's model, which writes the rationale, so the decision stays with the user (documented). | high |
| C7 | Denial memory | Scope: `approval_request` rows in state `denied` (an owner, delegate or operator denial; `expired` stays per run as today) of any run with `started_by = 'capability'` whose task has the same `parent_task_id`. Key: the existing `ApprovalKey` (a statically gated tool is keyed `Tool(name)`, so one denial blocks that tool for every sibling for the parent's lifetime; documented). Enforcement: (i) at every execution start, including resumes, sibling denials are loaded into `TurnApprovals` alongside the run's own; (ii) the gate pre-check: in the `Disposition::Park` branch, a live indexed query for a sibling `denied` row with this key returns `Refusal::RepeatDeclined` through the gate's `refuse`, which audits it, records the key and counts `refused`, and does not call `claim_park`; the run continues; (iii) the authoritative re-check in `park_run` (C17). A sibling denial never reveals who denied. An approved parked call that resumes is not re-checked against sibling denials (its owner decided that exact call). | high |
| C8 | Prompt-rate limits | All checks apply to capability-started runs only. Pre-check in the gate (live query; refusal visible to the model; the run continues) and re-check in `park_run` (C17). Limits: pending parked requests per parent task at most `KUBECLAW_CAPABILITY_PARKED_PER_TASK` (default 1, `1..=4`); pending per principal across capability runs at most `KUBECLAW_CAPABILITY_PARKED_PER_USER` (default 3, `1..=20`); and requests CREATED by capability runs per principal in the last hour at most `KUBECLAW_CAPABILITY_PARKS_PER_HOUR` (default 10, `1..=100`). Over any limit: `Refusal::ApprovalBacklog`, reason `approval_backlog`, text "Approval requests are limited right now. Try again later or finish without this call." (reveals nothing about other approvals). The counts JOIN `approval_request` to `agent_run` with `started_by = 'capability'`, so model-started parks are not counted; pending counts use `state = 'pending' AND parked`; the hourly count covers rows created in the last hour whose state is not `refused`. Residual risks, documented: one opted-in capability can use all of a user's slots; changing arguments evades a `Call` denial key (bounded by the hourly rate). | high |
| C9 | Locks | In `park_run`: the run's task row `FOR UPDATE` (existing), then the per-conversation advisory lock (existing, in `code_collides`), then a new per-principal lock `pg_advisory_xact_lock(hashtextextended('approval_park:' \|\| principal, 0))` (capability runs only), then the sibling-denial check and the three counts, then the fence UPDATE. Nothing is written before the checks. The per-principal lock (not the child task row, which differs per sibling) is what serialises siblings and other capability runs of the same user. Decide, expire and cancel only lower the counts (a harmless race). No existing path takes the principal lock, so there is no inversion. | high |
| C10 | Timeout, cancellation, resume | All existing. Expiry is `min(KUBECLAW_AGENT_RUN_APPROVAL_SECONDS, child task deadline)`; the child's deadline is at most the parent's. Cancelling the run (gateway cancel), ending the parent (the 0120 cascade) or erasure ends the waiting run and cancels the request and its notice through the existing agent pass. A decision resumes through the existing claim. Tests prove each for capability runs. | high |
| C11 | Caps interplay | A waiting run still counts toward the per-task run cap (`KUBECLAW_AGENT_MAX_PER_TASK`, 4), the user's 20 running tasks and the agent caps. Parks per run stay at most 10. Documented. | high |
| C12 | kc-approval-ui | `fillMeta` adds rows "Started by" (`capability <name>`) and "Parent task" (`<external_id>`) when present; history rows (own and delegated) add "started by capability <name>"; the fake core gains both fields (null by default); node unit tests and fake Playwright tests; docs; a missing field on an older core renders nothing. Companion change in a separate repository (section 14). | high |
| C13 | Migration 0121 | Adds the state `refused` to the `approval_request` state CHECK (drop and re-add `approval_request_state_check`); drops and re-adds `approval_request_resolution_check` with `repeat_declined` and `approval_backlog`; adds a shape CHECK tying them together; recreates the `approval_event_created` constraint trigger with `WHEN (NEW.state <> 'refused')`; adds the partial index `approval_request (principal) WHERE parked AND state = 'pending'`. No `agent_run (task_id)` index: `agent_run_task_idx` exists. The hourly count uses the existing `approval_request_principal_created_idx`. A full stop under the release gate (section 7). | high |
| C14 | Out of scope | Foreground capability runs (stay excluded), service-mode runs, any capability decide path, notice-rate suppression, approvals for API runs beyond the existing ones. | high |
| C15 | Docs | Guide 5q and the porting checklist; the `uses.agents` object form; the ADMIN-API approval object; INSTALL (opt-in, the three variables, limits, rollout, migration 0121); PROJECT-STATE (sections 11 and 13); CHANGELOG; amendments to the CBR spec (section 9); docs pins. | high |
| C16 | Tests | Section 10. Every case of C16 (r1 + r2 + r3) is listed there. | high |
| C17 | Losing the race at park time | Self-refused park. `park_run` does EVERYTHING a normal park does, under the same fences and in the same transaction: the counts, the batch rows (`insert_rows`), `parked_call`, `approvals + 1` and the `approval_request` row. The differences: when the authoritative check fails (a sibling denial matching the key, or any C8 limit), the request is inserted ALREADY TERMINAL with state `refused` and `resolution` `repeat_declined` or `approval_backlog` (its own insert variant: `decided_at = now()`, no `channel_code_hash`), the run is set to `pending` instead of `waiting`, no notice is written, and `code_collides` has already run before the authoritative check whenever a notice is passed (section 5.4, step 2), so a self-refused park does not skip it; an `authz_audit` row is written in the same transaction (reason `repeat_declined` or `approval_backlog`, `via` the channel's). The run is then reclaimed by the normal agent pass (claim poll, not immediate), and the existing decided-parked-call resume (`load_resume_approvals`, `parked_step`) delivers the refusal to the model: `Refusal::of_decided` maps state `refused` to `Refusal::RepeatDeclined` or `Refusal::ApprovalBacklog` (arms BEFORE the `Expired` fallback; a `refused` row with an unknown resolution maps to `ApprovalBacklog`, failing closed). Consequences, all inside existing invariants: the execution number advances (`approvals + 1`, P17 holds); the unique pending-parked index is untouched; one lost race spends one of the run's 10 parks (documented; bounded); the batch rows are persisted exactly as for a park. A `refused` row is NOT listed on `/v1/approvals`, the SSE stream or the delegated views (it was never a question to the user); it is visible to operators on the admin approvals list; it does NOT count as a denial in any memory (C7 counts `denied` only); it is pruned by the existing retention. The coordinator's `park()` gets a `Park::Refused` arm: flush `outcome.notices`, settle the guard, do NOT emit `Created`, count `kubeclaw_agent_run_approvals_total{outcome="refused"}` once. | high |

## 4. Scope

In: the opt-in field and its validation; admission of an opted-in background start; the gate pre-checks; the park-time authoritative checks and the
self-refused park; migration 0121; owner/delegate/admin listing rules for `refused` rows; `started_via` and `parent_task` on every approval view; the
notice sentence; `pending_approval_id` and the transition-wait on the gateway run view; the SDK field; three environment variables; metrics; docs; the
kc-approval-ui companion change. Out: section 12.

## 5. Design

### 5.1 Opt-in: manifest schema and validation (C1, C2)

Types (`crates/store/src/registry.rs`):

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopedAgentUse {
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub approvals: bool,
}
```

- `AgentUse::ceiling()` returns `Some(&tools)` only when `tools` is `Some`; `AgentUse::approvals()` is false for `Name` and `s.approvals` for `Scoped`. Existing
  stored manifests re-serialise byte-identically (`tools` is `Some`, `approvals` is false and skipped). `approvals: null` or a non-boolean fails
  deserialisation (so the PUT refuses it and a stored one fails closed with the existing warning); `tools: null` deserialises to `None` (the schema refuses
  it earlier).
- JSON schema (`crates/proto/schemas/manifest-capability.schema.json`, `uses.agents` object): `required: ["profile"]`; `tools` as today; new
  `approvals: {"type": "boolean"}`; `additionalProperties: false`; `anyOf: [{"required": ["tools"]}, {"required": ["approvals"]}]`. The conformance fixtures
  (`crates/proto/tests/schemas.rs`) gain the `{profile, approvals: true}` and `{profile, tools, approvals: true}` forms and the refused `{profile}` and
  `{profile, approvals: "yes"}` forms.
- Validation (`crates/coordinator/src/admin/validation.rs`, `uses_name_errors`): per object entry, `tools` (when present) keeps `agent_ceiling_errors`
  (1..=64 distinct tool patterns); an entry whose `tools` is absent and `approvals` is false gets the error "uses.agents object entries must set tools,
  approvals: true or both"; at most 20 entries and unique profiles as today. An `approvals: true` entry whose profile names no approval-gated tool is not an
  error (the profile may change later).
- Application: `gateway/agent_runs_bg.rs` (`start` path, next to `ceiling`) reads `uses.agent_entry(&body.profile).is_some_and(AgentUse::approvals)` into a new
  `BackgroundRunRequest.approvals`. The foreground route (`gateway/agent_runs.rs`) is unchanged and ignores the key. The start BODY still refuses an
  `approvals` key (the existing "unknown key" 400 test stays): the opt-in is manifest-only, never the engine's request.

### 5.2 Admission: where `approval_reachable` comes from (C2)

- `BackgroundRunRequest` (`turn/agent/capability_bg.rs`) gains `approvals: bool`.
- `AdmitOrigin::CapabilityTask { via, run_id, ceiling, approvals }`; `admit_for_capability_task` takes it; `admit_core` builds
  `Detached { approvals, run_id, api_cap: false }` for it (the `false` literal at `mod.rs` `AdmitOrigin::CapabilityTask` arm is the one change). Then the
  existing line `let approval_reachable = match api { Some(d) => d.approvals, .. }` yields the opt-in, `list_for` and `effective_tools` keep the profile's gated
  tools, and `apply_ceiling` still narrows afterwards (grants, the channel ceiling and the manifest ceiling all still apply; the opt-in widens nothing but the
  reachability of approval).
- `pending_run` stores `approval_reachable: req.approvals`. A store test pins that the stored flag equals the requested one for both values, and that a
  resume keeps it (it is read from the row, never recomputed).
- `kubeclaw/run_agent` is still never offered to a capability-started run (`nest = false`); an anonymous principal's opted-in run keeps the flag but its
  calls get `Refusal::CannotWait` from `disposition_of` (nobody can decide for it).

### 5.3 The gate pre-checks (C7 ii, C8)

The code sample below is illustrative: the real pre-check lives in a helper with different argument and error plumbing.

Placement, in `crates/coordinator/src/turn/mod.rs` `approval_gate`: inside `if disposition == Disposition::Park { .. }`, immediately after the guard
`let Some(cell) = parked else { return refuse(Refusal::CannotWait).await }` and BEFORE the `NewParkedApproval` is built and `claim_park` is called. That
is after the `pre_approval` match (an approved parked call returns `GateOutcome::Proceed` above it and is never re-checked), after the `recorded(key)`
check, the size check and the `Disposition::Refuse` branch. The pre-check runs only when `RunGate.capability` is `Some`.

```rust
if let Some(cap) = run.and_then(|g| g.capability) {
    match capability_park_check(&deps.pool, cap, name, &key, &asked_reasons).await {
        Ok(ParkCheck::Clear) => {}
        Ok(ParkCheck::RepeatDeclined) => return refuse(Refusal::RepeatDeclined).await,
        Ok(ParkCheck::Backlog) => return refuse(Refusal::ApprovalBacklog).await,
        Err(_) => return refuse(Refusal::CannotWait).await, // fail closed
    }
}
```

`refuse` is the gate's existing closure: it sets the run-approval metric to `refused`, writes the `authz_audit` row with `Refusal::reason()`, records the key
in `TurnApprovals` (`refuse_resolved`) and returns `GateOutcome::Refused(FailureCode::ApprovalDeclined, error_result(..))`, so the model sees the text and
the run continues. A refused `Backlog` is recorded in the per-execution `TurnApprovals`, so the identical call is refused again in the same execution
without a query (the model may retry after the next resume).

`RunGate` (`turn/mod.rs`) gains `capability: Option<CapabilityGate<'a>>`, `CapabilityGate { run: Uuid, principal: Uuid, limits: &'a CapabilityParkLimits }`,
set by both construction sites in `turn/agent/run.rs` (`drive` and `approved_step`) from `Background.started_by_capability` (new; set in
`task/agent.rs` `execute` from `row.started_by == "capability"`), `adm.run_id`, `inner.principal` and
`deps.turn_control.agent_run_limits()`. `None` for every other run and for a turn's own calls.

New `Refusal` variants (`turn/approval.rs`; `reason()`, `text()`, `failure::from_approval_refusal` (both map to `ApprovalDeclined`) and every exhaustive
match are extended; `Refusal` stays exhaustive on purpose):

| Variant | `reason()` (audit) | `text()` (what the model sees) |
|---|---|---|
| `RepeatDeclined` | `repeat_declined` | "The user declined this tool call." (the text of `Declined`; it never says who denied it) |
| `ApprovalBacklog` | `approval_backlog` | "Approval requests are limited right now. Try again later or finish without this call." |

`Refusal::of_decided(state, resolution)` gains, BEFORE the `_ => Expired` arm: `("refused", Some("repeat_declined")) => RepeatDeclined`,
`("refused", _) => ApprovalBacklog` (covers `approval_backlog` and, failing closed, any unknown resolution).

Execution-start load (C7 i), `task/agent.rs` `execute` next to `load_resume_approvals`: for a capability run, `approval_request::sibling_denied_of_run(pool,
run)` returns the `DeclinedRequest`s (state `denied`, of other runs with `started_by = 'capability'` under the same parent task, newest 200) and
`turn/agent/run.rs` records each with `approvals.record_stored(.., Refusal::RepeatDeclined)` beside the run's own declined set (`approvals.record_stored(&d.tool,
.., Refusal::of_decided(..))`), so the first `recorded(key)` check of the gate already refuses them.

Store checks (`crates/store/src/approval_request.rs`), ONE implementation shared by the gate pre-check (on the pool, no locks) and `park_run` (inside its
transaction, under the locks):

```rust
pub struct CapabilityParkLimits { pub per_task: i64, pub per_user: i64, pub per_hour: i64 }
pub enum ParkCheck { Clear, RepeatDeclined, Backlog }

/// `matches(arguments_sha256, reasons)`: whether a stored sibling denial has this call's `ApprovalKey` (the coordinator passes
/// `|d, r| ApprovalKey::stored(tool, d, r) == key`, so the store never reimplements the key rule).
pub async fn capability_park_check(
    conn: &mut PgConnection, run: Uuid, principal: Uuid, tool: &str,
    matches: &dyn Fn(&str, &Value) -> bool, limits: &CapabilityParkLimits,
) -> anyhow::Result<ParkCheck>
```

SQL (all index-backed; `$parent` is read by joining the run's own task, so no coordinator-side parent lookup):

```sql
-- own parent (a capability run always has one; none found = Backlog, fail closed)
SELECT c.parent_task_id FROM agent_run own JOIN task c ON c.id = own.task_id WHERE own.id = $1;

-- sibling denial candidates (checked with `matches`)
SELECT a.arguments_sha256, a.reasons
  FROM approval_request a
  JOIN agent_run r ON r.id = a.agent_run_id
  JOIN task t ON t.id = r.task_id
 WHERE t.parent_task_id = $parent AND r.started_by = 'capability'
   AND a.state = 'denied' AND a.tool = $tool
 ORDER BY a.decided_at DESC LIMIT 200;

-- pending parked per parent task
SELECT count(*) FROM approval_request a JOIN agent_run r ON r.id = a.agent_run_id JOIN task t ON t.id = r.task_id
 WHERE a.parked AND a.state = 'pending' AND r.started_by = 'capability' AND t.parent_task_id = $parent;
-- pending parked per principal (all capability runs)
SELECT count(*) FROM approval_request a JOIN agent_run r ON r.id = a.agent_run_id
 WHERE a.parked AND a.state = 'pending' AND r.started_by = 'capability' AND a.principal = $principal;
-- created in the last hour, refused rows excluded
SELECT count(*) FROM approval_request a JOIN agent_run r ON r.id = a.agent_run_id
 WHERE a.principal = $principal AND r.started_by = 'capability' AND a.parked AND a.state <> 'refused'
   AND a.created_at > now() - interval '1 hour';
```

Order: sibling denial first (`RepeatDeclined`), then `per_task`, `per_user`, `per_hour` (`count >= limit` is `Backlog`). The calling run's own pending count is
zero (it is running), so `>=` is the right test. Pending counts include a request past `expires_at` until the agent pass sweeps it (seconds); that
over-counts, which is the fail-closed side.

### 5.4 `park_run` (C9, C17)

Signature: `park_run` gains `sibling_match: &dyn Fn(&str, &Value) -> bool` and `limits: &CapabilityParkLimits` (the existing `#[allow(clippy::too_many_arguments)]`
stays). The `Park` enum (`crates/store/src/agent_run.rs`) gains `Refused(ParkRefusal)`, `ParkRefusal { RepeatDeclined, ApprovalBacklog }` with `as_str()` (the
resolution and audit reason).

Order inside the one transaction:
1. The run's task row `FOR UPDATE`; not `running` or past its deadline returns `Park::TaskEnded` (existing).
2. If `notice` is `Some`: `code_collides` (takes the per-conversation advisory lock; existing). A collision returns `Park::CodeCollision` and the caller
   regenerates the code; this is decided before the limit checks, and a retry is harmless.
3. Read the run's `started_by`, `principal` and parent (`SELECT a.started_by, a.principal, c.parent_task_id FROM agent_run a JOIN task c ON c.id = a.task_id WHERE a.id = $1`). When
   `started_by = 'capability'` (authoritative: the row, not the caller): `SELECT pg_advisory_xact_lock(hashtextextended('approval_park:' || $principal::text, 0))`,
   then `capability_park_check(..)`. The principal is the run row's (the later `ensure!` that `req.principal` equals it stays). A check result that the fence
   UPDATE then fails to apply (`Fenced`, `CapReached`) writes nothing.
4. The fence UPDATE (owner, execution, status `running`, `approvals < max_approvals`): as today but `status` is `'waiting'` for `Clear` and `'pending'` for a
   refusal, with owner and lease NULL, `parked_call` stored, `approvals = approvals + 1` and the counts written. Not matched: `Fenced` or `CapReached` as today.
   Nothing was written before this point.
5. `insert_rows` (the batch rows). Then, for `Clear`: `insert_in(.., parked = true)` and the notice, `Park::Parked`. For a refusal: the refused insert (below), then
   `insert_approval_audit_in(&mut *tx, principal, tool, resolution, Some(turn_id), "channel:<instance>", rationale, Some(run))`, no notice, `Park::Refused(r)`.

The refused insert is its own function (`insert_refused_in`): the same column list as `insert_row` plus `state = 'refused'`, `resolution`, `decided_at = now()`,
`parked = true`, `channel_code_hash` NULL and `owner_subject` NULL. It is never `pending`, so the unique pending-parked index is untouched, and the
`approval_event_created` trigger skips it (migration 0121). A run left `pending` with its `parked_call` is exactly what `decide_parked` produces, so the
claim, `load_resume_approvals` and `parked_step` need no new branch: the request row says `refused`, `of_decided` maps it, and the refusal result row is
appended and `parked_call` cleared in one write (`persist_from(.., Some(approval_id))`).

Coordinator `task/agent.rs` `park()` (`PARK_CODE_RETRIES` loop unchanged) passes the sibling predicate (`ApprovalKey::stored(&request.tool,
&request.arguments_sha256, &request.reasons)` compared with the stored candidate's key) and `deps.turn_control.agent_run_limits()`'s limits. New arm:

```rust
Ok(Park::Refused(why)) => {
    // flush outcome.notices as for Parked; guard.settle(false, "", 0, 0, 0);
    // NO ApprovalEvent::Created; record_approval(profile, "background", "refused") once
    // tracing::info!(run, approval, reason = why.as_str(), "a capability run's park was refused at the authoritative check");
    None   // the run is not terminal; `act.wait(&counts)` closes this execution's activity entry as for a park
}
```

### 5.5 The resume path for refused requests (C17)

`load_resume_approvals` is unchanged in shape: `approval_request::get(id)` returns the `refused` row, the consistency checks (run, digest, principal, tool) pass,
`Refusal::of_decided("refused", resolution)` gives `ParkedOutcome::Refused(..)`, and `parked_step` appends `Refusal::text()` as the call's tool result and
clears `parked_call` atomically. `declined_of_run` (states `denied`, `expired`) does not return it, so a backlog refusal is NOT remembered: the model may call
again later and is re-checked. The execution number advances (`claim_pending` sets `execution = resume_count + approvals`, and the park bumped `approvals`),
so T14 fencing is unaffected. The engine never sees `waiting` for a lost race: the run goes running, pending, running (C4).

### 5.6 Migration `0121_capability_run_approvals.sql` (C13)

```sql
-- docs/specs/2026-12-22-v2-capability-run-approvals.md C13, C17: a request a capability run's park was refused for is stored already terminal.

-- (1) the state CHECK: the inline constraint of migration 0070 (generated name approval_request_state_check; no later migration changes it).
ALTER TABLE approval_request DROP CONSTRAINT approval_request_state_check;
ALTER TABLE approval_request ADD CONSTRAINT approval_request_state_check
    CHECK (state IN ('pending', 'approved', 'denied', 'expired', 'cancelled', 'refused'));

-- (2) the resolution CHECK (migration 0103's list plus the two refusal reasons).
ALTER TABLE approval_request DROP CONSTRAINT approval_request_resolution_check;
ALTER TABLE approval_request ADD CONSTRAINT approval_request_resolution_check
    CHECK (resolution IN ('channel', 'api', 'admin', 'delegate', 'timeout', 'turn_cancelled', 'record_failed', 'coordinator_restart',
                          'repeat_declined', 'approval_backlog'));

-- (3) the shape: a refused row carries a refusal resolution and a decision time, and only a refused row carries a refusal resolution.
ALTER TABLE approval_request ADD CONSTRAINT approval_request_refused_shape
    CHECK ((state = 'refused') = COALESCE(resolution IN ('repeat_declined', 'approval_backlog'), false)
           AND (state <> 'refused' OR (parked AND decided_at IS NOT NULL)));

-- (4) a refused row was never a question to anyone: no `created` event (the stream, the wake signal). The function approval_event_write()
-- (migration 0116) is unchanged; its UPDATE trigger approval_event_resolved never fires for a row that is born terminal.
DROP TRIGGER approval_event_created ON approval_request;
CREATE CONSTRAINT TRIGGER approval_event_created AFTER INSERT ON approval_request
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (NEW.state <> 'refused')
    EXECUTE FUNCTION approval_event_write();

-- (5) the per-principal pending count of C8 (the per-task count uses task_parent_idx and agent_run_task_idx; the hourly count uses
-- approval_request_principal_created_idx).
CREATE INDEX approval_request_parked_pending_principal_idx ON approval_request (principal) WHERE parked AND state = 'pending';
```

- The migration runs at startup before any listener serves (as 0099); `approval_request` is bounded by retention, so the validating scans are short, and
  the index build blocks writes to the table for its duration. An index-and-constraint migration is still a full stop under the release gate: mark it
  `@full` in `e2e/gate/affected.map` (as 0120), and INSTALL's "Upgrading" says to stop every replica before starting the new binary (an old replica would
  reject a `refused` row it cannot parse as an approval state, and does not know the new manifest key either).
- A store test (`migrations_ha_approvals.rs` pattern) asserts the constraint names exist before the migration, the new CHECKs accept and refuse the right
  rows (a `refused` row without `decided_at` or with `resolution` NULL is refused; a `pending` row with a refusal resolution is refused), and that inserting
  a `refused` row writes no `approval_event` while inserting a `pending` one still does.

### 5.7 List and by-id exclusion of refused rows (C17, corrections 2 and 3)

Enums (`turn/approval.rs`): `ApprovalState::Refused => "refused"` and `Resolution::RepeatDeclined => "repeat_declined"`, `Resolution::ApprovalBacklog =>
"approval_backlog"` in the `wire_enum!` lists, which regenerate `ALL`, `as_str` and `parse`. The OpenAPI enums (`admin/openapi/enums.rs`:
`approval_statuses`, `resolutions`) follow from `ALL`; the `ApprovalStatus` description notes that `refused` occurs on the operator surface only; the
pinned enum lists (the openapi pins, `docs_admin_api.rs`) and `docs/openapi.json` are regenerated. `ApprovalView::from(&ApprovalRow)` parses both columns with
`unwrap_or(Cancelled)` as today; with the new variants a refused row reads as `refused`.

Store: `list_page` and `list_page_for` take `include_refused: bool` and add `AND ($n OR a.state <> 'refused')`. The pending lists (`list_parked_pending*`,
`pending_page*`, `PARKED_SELECT`) already select `state = 'pending'` only. `approval_request::get`, `get_many` and `approval_live::get_in` keep returning
refused rows (the resume, the admin views and the stream's row reads need them).

Routes:
- Admin (`admin/approval_routes.rs` `list_approvals_route`): `include_refused = true`; `status=refused` is accepted (a new `check_status_admin` allows the sixth
  value; the owner and delegate `check_status` keeps the five values and answers `400 invalid_status` for `refused`); `GET` and deny read the row as today.
  An operator `deny` of a refused row answers `409 not_pending` with `status: refused`.
- Owner (`admin/approval_api.rs`): `list_route` passes `include_refused = false`; `owner_object` returns `None` (404 `not_found`) for a refused row;
  `undecided` and `not_pending_as` answer `not_found()` instead of `not_pending(..)` when the stored state is `refused`, so a decide on a refused id is
  indistinguishable from an unknown one.
- Delegated (`admin/delegated_approvals.rs` list and `get_route`, `admin/delegated_decision.rs`): `include_refused = false`; a refused row is `404` on get and
  decide.
- The SSE streams need nothing: no `approval_event` is written for a refused row, and the snapshot reads pending rows only.

### 5.8 `ApprovalView`: `started_via` and `parent_task` (C5)

```rust
pub started_via: Option<String>,            // "capability:<name>" or null
pub parent_task: Option<ParentTaskLabel>,   // { id: Uuid, external_id: String } or null
```

`ParentTaskLabel` is a new `Serialize` struct beside `AgentRunLabel`. Every place that builds or consumes them:

| Site | Change |
|---|---|
| `store/src/approval_request.rs` `ApprovalRow` | New fields `started_via: Option<String>`, `parent_task_id: Option<Uuid>`, `parent_task_external_id: Option<String>`. |
| `COLUMNS` / `FROM_JOINS` | Add `r.started_via, pt.id AS parent_task_id, pt.external_id AS parent_task_external_id`; `FROM_JOINS` appends `LEFT JOIN task ct ON ct.id = r.task_id LEFT JOIN task pt ON pt.id = ct.parent_task_id`. |
| `get`, `list_page`, `list_page_for` | Switch from their inlined copies to `{COLUMNS} {FROM_JOINS}` so there is one definition. |
| `PARKED_SELECT` | Same three columns and the two joins in its own literal (it also selects `NULL::text AS canonical_args`). |
| `turn/approval.rs` `From<&ApprovalRow> for ApprovalView` | `started_via: r.started_via.clone()`; `parent_task: r.parent_task_id.zip(r.parent_task_external_id.clone()).map(..)`. |
| `turn/mod.rs` live gate view (`prompt_and_wait`, the `ApprovalView { .. }` literal) | `started_via: None, parent_task: None` (an in-turn request is never a capability background run's). |
| `admin/approval_api.rs` `to_json`, `admin/approval_routes.rs` `admin_json`, `admin/approval_stream.rs` `render` | No change: serde serialises the struct (owner, admin, SSE). |
| `admin/delegated_approvals.rs` `delegated_json` | The exhaustive destructure gains both fields; both are shown to an `approvals_read` delegate (the keys `started_via` and `parent_task` join the `json!` allow-list). |
| `admin/openapi/components.rs` `approval_props` | `("started_via", nullable(string()))`, `("parent_task", nullable(r("ApprovalParentTask")))` and the new component `ApprovalParentTask {id: uuid, external_id: string}`; `delegated_approval` inherits them. |
| Test fixtures building `ApprovalView { .. }` | `activity/tests.rs`, `admin/approval_routes.rs`, `admin/delegated_approvals.rs`, `turn/approval.rs` tests and the integration tests `approval_waits.rs`, `approval_forwarding.rs`, `approval_rows.rs`, `docs_admin_api.rs` get the two fields (`None`). |

The channel protocol `Approval` (`ApprovalView::to_proto`) is unchanged: the two fields never reach channel adapters.

### 5.9 The notice text (C6)

`ParkedNoticeInput` (`turn/approval.rs`) gains `started_by_capability: Option<&str>`. `task/agent.rs` `park` derives it from `row.started_via`: only a value that
strips the prefix `capability:` and passes `valid_capability_name` is used; anything else is `None` (the text then is today's). `render_parked_notice` inserts
`It was started by capability `<name>`.` (name through `inline_code`) directly after the sentence that ends with the arguments fingerprint, in both variants:

- default: "kubeclaw: A background task (profile `X`) is waiting for your approval to call `T` (arguments fingerprint `f`). It was started by capability `C`. Review and approve it in the approval UI: <link>. To refuse it here, reply: /deny CODE. Expires at ... UTC."
- with arguments (`settings.arguments` and the arguments fit): "... to call `T` with these arguments:\n<args>\n(arguments fingerprint `f`). It was started by capability `C`. You can also review it ... To allow it, reply: /approve CODE. To refuse it, reply: /deny CODE. Expires ..."

A text without `started_via` (a model-started run) is byte-identical to today's. The existing notice tests keep passing; new tests pin both variants.

### 5.10 The gateway run view and the transition-wait (C4)

- `store::agent_run` `CHILD_RUN_SELECT` adds `CASE WHEN r.status = 'waiting' THEN r.parked_call->>'approval_id' END AS pending_approval_id`; `ChildRun` gains
  `pending_approval_id: Option<Uuid>` (parsed; an unparsable value is `None`), read by `child_run_from`. This is the id only, never the call (the same rule as
  `pending_approval_id` on the admin views). `gateway/agent_runs_bg.rs` `view_json` inserts `"pending_approval_id": child.pending_approval_id` (null unless
  `waiting`), so the start answer, `get` and the list items all carry it. `approvals` (the stored flag, from `run_view::base`) is now true for an opted-in run;
  CBR 5.7's "`approvals` false" is amended (section 9).
- `wait_for`: `armed = status != waiting` at the start of the wait. Each poll: status `waiting` and `armed` returns the fresh view; status not `waiting`
  sets `armed = true`; a terminal run, the deadline or a vanished run end the wait as today. So: a wait started on `running` returns when the run parks; a wait
  started on `waiting` blocks until terminal, until the run left `waiting` and parked AGAIN, or until the timeout (existing loops never spin). `get`'s guard
  `wait > 0 && !terminal` and the permits are unchanged. The poll is 1 s, so a park decided within one poll interval is missed by the wait; the next `GET`
  shows the truth (documented).
- The delegated and admin run views are unchanged (`delegated_runs.rs` still removes `pending_approval_id`).

### 5.11 The SDK `RunView` (C4)

`crates/capability-sdk/src/gateway.rs` `RunView` gains

```rust
/// The approval a `waiting` run is parked on (the user decides it; the engine never can). `None` unless `status` is `waiting`.
#[serde(default)]
pub pending_approval_id: Option<String>,
```

The type is `String`, as every id of the SDK (`id`, `parent_task.id`); `uuid` is a dev-dependency only. The doc of `AgentRuns::get` describes the
wait semantics ("returns when terminal or when the run enters `waiting`; check `status`"). The example `examples/background_runs.rs` `wait_for_run` logs
when `status == "waiting"` (it tells its "user") and keeps polling. SDK tests (`tests/gateway.rs`, local axum fake) cover the field present, absent and null.

### 5.12 Configuration (C8)

| Variable | Default | Range | Meaning |
|---|---|---|---|
| `KUBECLAW_CAPABILITY_PARKED_PER_TASK` | 1 | `1..=4` | pending parked requests per parent task |
| `KUBECLAW_CAPABILITY_PARKED_PER_USER` | 3 | `1..=20` | pending parked requests per user across all capability runs |
| `KUBECLAW_CAPABILITY_PARKS_PER_HOUR` | 10 | `1..=100` | parked requests per user created by capability runs in the last hour |

ASCII digits only; anything else aborts startup. Parsed in `config.rs` beside `parse_agent_max_per_task` with `parse_bounded_seconds` (new
`parse_capability_parked_per_task`, `_per_user`, `parks_per_hour`), carried in `AgentRunLimits` (`turn/control.rs`: `capability_parked_per_task`,
`capability_parked_per_user`, `capability_parks_per_hour`, defaults as constants, `Default`; the whole-struct assertion in the control tests is updated), listed
in the env-reference test array in `config.rs`, and in `docs/INSTALL.md` (variable table and "Operating subagents"). `CapabilityParkLimits` is built from
them where the gate and `park()` need it.

### 5.13 Metrics

No new series. `kubeclaw_agent_run_approvals_total{profile,mode,outcome}` already counts `approved`, `denied`, `expired`, `cancelled` and `refused`; capability runs
land under `mode="background"`. A gate pre-check refusal counts `refused` once (through `refuse`); a `Park::Refused` counts `refused` once in `park()` (the gate
disarmed its metric for the park path). `kubeclaw_agent_runs_total{.., started_by="capability", status="waiting"}` is unchanged (parks do not end a run). There
is no `started_by` label on the approvals series (changing a label set is avoided); operators separate capability approvals through the audit rows (`via`,
`agent_run_id`) and the `started_via` on the approval views. The metric help text and INSTALL's metrics table say that `refused` now also covers backlog and
repeat refusals of capability runs.

## 6. Error and refusal table

Model-facing (the tool result of the gated call; the run continues unless noted):

| Condition | Reason (audit) | Text |
|---|---|---|
| a sibling of the same parent task was denied the same call (live check, or recorded at start) | `repeat_declined` | "The user declined this tool call." |
| a per-task, per-user or hourly limit is reached | `approval_backlog` | "Approval requests are limited right now. Try again later or finish without this call." |
| the same, lost to a race at park time (C17) | `repeat_declined` or `approval_backlog` (also the `refused` row's resolution) | the same text, delivered on the resume |
| the run already parked 10 times | `too_many_approvals` | "This run has asked for approval too many times." (existing) |
| anonymous principal, or the run does not persist or is not resumable | `cannot_wait` | "This tool needs approval, but this run cannot wait for one." (existing) |
| the opt-in is off | `no_user` (the tool is not even offered) | existing |
| denied by owner, delegate, operator; expired or cancelled | `declined`, `delegate_denied`, `operator_denied`, `expired` | existing texts |

API and gateway:

| Surface | Condition | Result |
|---|---|---|
| manifest PUT | an object entry with neither `tools` nor `approvals: true`; `approvals` not a boolean; `tools: []` | refused by manifest validation / schema |
| gateway start body | an `approvals` key | 400 `invalid_request_error` (unknown key; unchanged) |
| `GET /v1/approvals`, `/:id`, `/:id/decision`, SSE | the engine's Task token | 401 or 403 (never accepted; tested on every route) |
| owner or delegate: list | `status=refused` | 400 `invalid_status` |
| owner or delegate: get or decide | a `refused` row | 404 `not_found` |
| admin: list `status=refused` | | 200 (admin only) |
| admin: deny a `refused` row | | 409 `not_pending` with `status: refused` |
| gateway `GET /v1/agent-runs/:id[?wait=]` | a `waiting` run | 200 with `status: waiting`, `pending_approval_id` set |

Unchanged: decide on a decided or expired row 409 `not_pending`, wrong digest 409 `arguments_mismatch`, and every start error of CBR section 6.

## 7. Compatibility, rollout, HA

- Release: migration 0121 and the new manifest key are a full stop in active mode (stop every replica, migrate, start); documented in INSTALL "Upgrading". A
  replica that does not know the key reads an object entry carrying it as declaring nothing (existing fail-closed warning); roll every replica before an
  operator writes the key.
- HA: every check is a row read or write under the fences that already serialise parks (task row, run row) plus the new principal lock; the SSE and wake
  signals come from the approval event triggers, so a replica that did not park still announces. The pending count over-counts an expired-but-unswept
  request until the agent pass runs; nothing counts a decided one.
- A `refused` request survives retention exactly like any resolved row.

## 8. Security properties

- Only the run's principal approves, or a delegate with the tool grant; the operator may deny. The engine holds a Task token on the gateway; the approval
  routes live on the admin listener and never accept it. The engine sees the id of the request, never its arguments (they stay in `parked_call`, served to the
  owner only while pending).
- The opt-in widens exactly one thing: an opted-in run keeps the profile's gated tools (still narrowed by the user's grants, the channel ceiling and the
  manifest ceiling) and can park on them. Every call still needs the user's approval; the digest binding, the single execution and the re-admission against
  current state (ARA P10) are unchanged.
- Denial memory and the limits fail closed (a query error refuses the call). The limits are per user, so one user's capability cannot starve another's.
- The channel notice carries a capability name from the stored, validated `started_via` and nothing the capability chose; the capability's `external_id` is
  structured data rendered as text by clients.

## 9. Amendments to the capability-background-runs spec (docs/specs/2026-12-22-v2-capability-background-runs.md)

- B6 point 4 becomes: "(4) The parked-approval notice (`task/agent.rs` `park`): an EXCEPTION to 'a child produces nothing toward the channel', and only for a
  run of a capability whose `uses.agents` entry opted in (`approvals: true`, B17 as amended): one notice per park into the parent task's conversation, with
  the sentence naming the capability. A run that did not opt in never parks." The side-effect file table row for `turn/notice.rs` / `task/agent.rs` changes
  from "the parked-approval notice is unreachable (B17)" to "the parked-approval notice is reachable only for an opted-in capability (B17); it is the one
  exception".
- B14 gains: "`pending_approval_id` (uuid while `waiting`, else null); `approvals` mirrors the stored flag; `?wait=` also returns on a transition into
  `waiting`" (B13's wait description is amended the same way), and section 5.7's JSON gains the key and drops "`approvals` false".
- B17 becomes: "Approvals inside these runs: an operator opt-in per capability and profile, `uses.agents: [{"profile": "...", "approvals": true}]`, background runs only
  (docs/specs/2026-12-22-v2-capability-run-approvals.md). Foreground capability runs stay excluded (`approval_reachable = false`)."
- 5.8 (manifest `uses.agents` object form): `tools` becomes optional and `approvals` is added; 5.4's "sets `approval_reachable = false`" is amended; 6's `waiting`
  note in the guide text (section 8 of that spec) is amended in the docs.
- Section 10's limits gain a cross-reference to this spec's residual risks.

## 10. Testing

### 10.1 Unit

- Manifest: `ScopedAgentUse` round trip (absent `tools`, false `approvals` skipped; existing entries byte-identical); the validation matrix (object with neither,
  `approvals: false` alone, `tools: []`, `approvals` non-boolean, duplicates, 21 entries); `AgentUse::ceiling()` and `approvals()`; the schema conformance
  fixtures (positive and negative).
- `Refusal`: `reason()`, `text()`, `from_approval_refusal` for both variants; `of_decided` for `refused` (both resolutions, an unknown resolution, and that
  the `refused` arms precede the `Expired` fallback); `ApprovalState::ALL` and `Resolution::ALL` complete and in sync with the migration's CHECK lists (a
  test parses the migration text).
- The park cell and the gate pre-check order: a sibling denial returns `Refused` and never calls `claim_park`; an approved pre-approval returns `Proceed`
  before the pre-check.
- Config: the three parsers (default, bounds, non-digit, empty, sign, whitespace), and the env-reference array.
- `render_parked_notice`: both variants with and without `started_by_capability`; a `started_via` that fails validation yields today's text.
- The `wait_for` predicate (armed/unarmed transitions) as a pure function over a status sequence.
- `ApprovalView` serialisation: `started_via` and `parent_task` present and null; the delegated allow-list.

### 10.2 Store and coordinator integration (real Postgres)

Store (`crates/store/tests`, a new `capability_run_approvals.rs` plus the migration test):
- Migration 0121 (the constraint names, the new CHECK behaviour, no `created` event for a refused insert, the other triggers still fire).
- `capability_park_check`: sibling denial matched by `Tool` and by `Call` key (static gate, guard-ask, sandbox reasons), an `expired` sibling does not count, a
  denial under another parent does not count, a model-started run's denial does not count; the three counts (pending per task, per user, last hour), a
  `refused` row excluded from the hour, a missing parent fails closed.
- `park_run` for a capability run: clear park (as today plus the principal lock); each refusal produces a `refused` request, status `pending`, `approvals + 1`,
  batch rows persisted, `parked_call` kept, no notice, one audit row; a non-capability run is not subject to any check; fenced, task-ended and cap-reached
  paths unchanged; lock order (no deadlock under concurrent parks of siblings and a parent end).
- Concurrency: two siblings parking concurrently under per-task cap 1 (exactly one `waiting`, one `refused`); N concurrent parks by one user under per-user
  cap 3; the hourly limit.
- Listing: `list_page` and `list_page_for` with `include_refused` both ways; `ApprovalRow` carries `started_via` and the parent for every select shape.
- `ChildRun.pending_approval_id` set only for `waiting`.

Coordinator (`crates/coordinator/tests/capability_run_approvals.rs`, fake LLM, in-process gateway and admin API) - every C16 case:
- Opt-in off: the gated tool is excluded and the call is refused `no_user` (the existing `approvals_are_excluded` test is kept as this case); the stored flag is false.
- Opt-in on: the gated tool is kept (narrowed by grants and the ceiling), the run parks; `/v1/approvals` shows the request with `started_via` and `parent_task`
  (list, get, SSE snapshot and event); the admin and delegated views carry both fields; the channel notice has the exact new sentence and no `external_id`;
  the owner approves, the run resumes, the tool runs once with the approved arguments and the run completes; the stored flag is true and survives a resume.
- A delegate decides; an operator may deny but cannot approve.
- Deny: a SIBLING run of the same parent task issuing the identical call is refused `repeat_declined` with no new request (at start, from the loaded memory),
  and one sibling denied while another is executing is caught by the gate pre-check (no request is created); a run of ANOTHER parent task is not affected;
  a `Call`-keyed denial does not block different arguments.
- The race version of a sibling denial: the denial commits between the pre-check and `park_run` and gives a `refused` request with resolution `repeat_declined`,
  the refusal text in the run's transcript after the resume, and the request is not listed on `/v1/approvals`.
- Limits: per-task cap refusal `approval_backlog` (text exact, no information about other approvals); per-user cap; the hourly rate; the model-started parks are
  not counted; after the pending request is decided the next call parks.
- Two sibling runs park concurrently under per-task cap 1: one parks; the other produces a `refused` request (resolution `approval_backlog`), resumes and gets
  the refusal text in its transcript, is never `waiting`, and the request is not listed on `/v1/approvals`; execution numbers stay distinct across the
  self-refused park (`execution = resume_count + approvals`).
- A `refused` request is not a denial: it is not loaded into any memory, and it does not block a later identical call.
- The refused row: 404 on the owner's and a delegate's get and decide, absent from their lists and the SSE stream, `status=refused` is 400 for them and 200 for
  an admin, visible to the admin list, pruned by `prune_resolved_older_than`.
- Timeout, cancellation and end: expiry gives the model the expiry text and the run continues; the gateway cancel, the parent's end (the 0120 cascade) and an
  erasure each end the waiting run and cancel its request and notice.
- The engine cannot decide: the engine's Task token is rejected (401 or 403) on every approval surface: `/v1/approvals` list, get, decision route and the SSE
  stream (and the admin and delegated equivalents).
- The gateway view: `waiting` with `pending_approval_id` (list items and get); null after the decision; `?wait=` returns on the transition into `waiting` and
  blocks when the run is already waiting (until a decision, terminal or its timeout); a start answer carries `pending_approval_id: null`.
- Expiry never outlives the child's deadline; a waiting run still counts toward the per-task and per-user run caps.
- A resumed approved call is not re-checked against a later sibling denial; a changed digest at resume re-parks and the pre-check applies to the new call.
- The drift test: the `matches` predicate (`ApprovalKey::stored`) agrees with `ApprovalKey::live` for every reasons shape.

### 10.3 e2e (cluster; the run is pending)

Extend `e2e/tests/capability_background_runs.rs` with an approval case: `echo_uses` gains an approvals flag (the echo manifest's `uses.agents` entry gets
`approvals: true`), a registered `requires_approval` tool is granted to the user, the fake LLM scripts a call of it inside the run; assert the run reaches
`waiting` with `pending_approval_id` through the SDK `AgentRuns::get` (with `wait`), the user's `/v1/approvals` lists it with `started_via capability:echo` and
`parent_task`, the user approves through the API, the run completes and its result is read before the parent completes; a second case denies it and asserts
the sibling's identical call is refused. The file stays mapped in `e2e/gate/affected.map`; the new source paths (`crates/store/src/approval_request.rs`,
`crates/coordinator/src/turn/mod.rs` already map elsewhere) are added to the `capability_background_runs` line, and the migration is `@full`. The cluster run
has not been done at the time of writing (as for the previous cycle); the integration level above is the evidence until it is.

### 10.4 UI (companion repository)

Node unit tests for `fillMeta`, `runText` and the history rows (present, absent, a hostile `external_id` rendered as text); fake-core Playwright tests (a card
with `started_via` and `parent_task`, a card without, the delegated view); the fake-core Rust tests for the serialiser and `create_approval`.

## 11. Docs to change

- `docs/capability-author-guide.md`: 5q "Starting subagent runs": the `approvals` opt-in (who must set it: the operator, in the capability's manifest), `waiting` and
  `pending_approval_id`, the wait semantics, denial memory (parent task, keyed by tool or by exact arguments), the three limits and the backlog text, how the
  user is reached (the notice in the task's conversation, `/v1/approvals`, kc-approval-ui, delegates), that the engine cannot decide, and that the line
  stating `waiting` "never occurs for these runs" (near the status list of the run view) is replaced. The porting checklist ("Porting an agent framework")
  gains: "GET the run first; if it is `waiting`, tell the user and then wait (a wait that starts on a waiting run blocks until it changes or times out)", and
  "a backlog or repeat refusal text is the model's, not an error of the run".
- The `uses.agents` object form in the guide's manifest reference (5r and the section 1 line): `tools` optional, `approvals`.
- `docs/ADMIN-API.md`: the approval object gains `started_via` and `parent_task` (`docs_admin_api.rs` derives the field set from code); the state `refused` and the
  resolutions `repeat_declined` and `approval_backlog` (operator list only); `status=refused` for admins; the run view's `approvals` note (line on
  "whether the run may park") now covers capability runs.
- `docs/INSTALL.md`: the three variables (table and "Operating subagents"), the opt-in and its rollout rule, migration 0121 under "Upgrading" (full stop), the
  `refused` outcome of the metric, the limits and who is reached, and the "Approvals in nested runs" / "Which runs" text that says capability-started runs
  keep the stripped list (background runs of an opted-in capability now park).
- `docs/PROJECT-STATE.md`: find the highest risk number first (it is 519 at the time of writing; re-check before writing) and continue from it, so 520 onward.
  Rewrite risk 300's clause "capability-started runs and runs whose parent had no user keep the stripped list and the `no_user` refusal" to say that
  capability-started BACKGROUND runs may park when the operator opted in (foreground capability runs and runs whose parent had no user are unchanged). Risk 335
  ("A child of a background run cannot use approval-gated tools") concerns nested children and is unchanged. Status table row and "Current numbers" gain
  migration 0121, the three variables and the new highest risk. New residual risks (section 13). Update the capability-background-runs row (line "new accepted
  risks 513 to 519") only by cross-reference.
- `CHANGELOG.md` `[Unreleased]`: Added (the opt-in, `started_via` and `parent_task` on approvals, `pending_approval_id` on the gateway run view and the SDK,
  the transition-wait), Operator change (three variables, migration 0121, the `refused` state, a full-stop release).
- `docs/openapi.json`: regenerate (`cargo test -p kubeclaw-coordinator --test docs_openapi regenerate -- --ignored`).
- `docs/scenario-gaps.md`: update the row near the `no_user` line that says capability runs have no queued approval.
- The amendments of section 9 in the capability-background-runs spec.
- Docs pins: `e2e/tests/docs_subagents.rs` (the risk 300 pin text, the 5q strings, a new test `capability_run_approvals_are_documented` pinning the opt-in
  field name, the three variables in INSTALL, the new risk numbers, the porting-checklist sentence and the CHANGELOG entry); `docs/DOC-TESTS.md` names it;
  `docs_admin_api.rs`, `docs_env_reference.rs`, `docs_error_codes.rs` and `docs_derived.rs` are run and updated for the new fields, variables and states.

## 12. Non-goals

- Foreground capability runs (they stay excluded) and Turn-mode background runs.
- Service-mode runs; any capability-side decide path or an approval route for the Task token.
- Notice-rate suppression or batching (a suppressed notice would leave a request the user never sees; refusing is fail closed and visible).
- A per-capability (rather than per-user and per-parent-task) limit, an `approve always`, or a denial memory beyond the parent task's life.
- Approvals for API runs beyond the existing ones; a `started_by` label on the approvals metric.
- Showing the arguments to the engine, or any engine-supplied rationale beyond what the run's model writes.

## 13. Accepted limits and residual risks (numbered after finding the highest, see section 11)

- One opted-in capability can use all of a user's approval slots (the per-user limits are not per capability), so its pending requests can crowd out a second
  capability's runs of the same user until they are decided or expire; the operator chooses which capabilities to opt in.
- A `Call` denial key is evaded by changing the arguments; the hourly limit bounds how often the user is asked. A statically gated tool is keyed by tool, so one
  denial blocks that tool for every sibling for the parent task's life (documented).
- The capability's instructions drive the run's model, which writes the approval's rationale: the rationale is untrusted display text (as for any run) and the
  decision stays with the user.
- A lost park race spends one of the run's 10 parks and delays the run by one claim poll; it is bounded by the cap.
- The pending counts include a request past its expiry until the agent pass sweeps it (fail closed).
- `?wait=` is a 1 s poll: a park decided within one poll interval is not seen as a transition; `GET` shows the current state.
- A `refused` row is operator-visible only; an owner cannot see that backlog or sibling refusals happened (the model's transcript and the audit rows show it).
- An opted-in profile that lists `kubeclaw/sandbox_exec` can park on sandbox commands; the operator reviews the profile before opting a capability in (risk 312
  and 516 apply).
- A parent whose conversation is on the system API channel gets no channel notice (the existing skip); the owner decides on `/v1/approvals`.
- Removing the opt-in does not stop runs in flight, and a parked request outlives it until it is decided or expires (as the ceiling, risk 514).
- Release is a full stop (migration 0121 and the manifest key).

## 14. kc-approval-ui (companion change, a separate repository)

kc-approval-ui is a separate repository (vanilla JS); this change lands there after the core change is merged, against an
OpenAPI document that has the two new fields. The implementer verifies the file list against that repository's tree. Files and fields, as of the last review:

- `app.js`: `fillMeta` (the shared meta-row builder for own and delegated cards) adds the rows "Started by" (`capability <name>`, from `started_via` by stripping
  `capability:`) and "Parent task" (`parent_task.external_id`), each only when present; the own and delegated history row builders add "started by capability
  <name>". All values are inserted as text nodes, never HTML (`external_id` is capability-chosen).
- `render.js`: the UI builds the "started by capability <name>" text with separate helpers beside `runText` (which keeps its own wording), shown when `started_via` is set.
- `delegated.js`: the delegated card and history rows use the same helpers (the delegated JSON carries both fields).
- The fake core `crates/kca-fake`: `state.rs` (the view serialiser) and `control.rs` (`create_approval`) accept and emit `started_via` and `parent_task` (null by
  default).
- Tests: node unit tests; Playwright "fake" project cases (card, history, delegated, absent fields); the Rust tests of the fake.
- Docs: `features.md`, `browser-api.md`, `CHANGELOG`.
- Behaviour against an older core: the fields are missing and nothing is rendered; against a newer core the UI ignores `refused` (it is never listed to an owner or
  a delegate).

## 15. Implementation order (for the plan)

1. Store: migration 0121, the enums (`ApprovalState::Refused`, the two resolutions), `ApprovalRow` fields and the five select shapes, `include_refused` on
   `list_page` and `list_page_for`, `capability_park_check`, `sibling_denied_of_run`, `insert_refused_in`, `park_run` changes and `Park::Refused`,
   `ChildRun.pending_approval_id`; store tests.
2. Manifest: `ScopedAgentUse`, `AgentUse::approvals`, schema, validation, conformance fixtures; tests.
3. Coordinator core: `Refusal` variants and `of_decided`, `RunGate.capability`, the gate pre-check, the execution-start sibling load, `park()`'s `Refused` arm,
   admission (`BackgroundRunRequest.approvals`, `AdmitOrigin::CapabilityTask`, `pending_run`), config and `AgentRunLimits`, the notice sentence.
4. Views and routes: `ApprovalView` fields, `delegated_json`, OpenAPI, the admin/owner/delegated refused rules, `check_status_admin`; the gateway view and
   `wait_for`; regenerate `docs/openapi.json`; coordinator integration tests.
5. SDK: `RunView.pending_approval_id`, example, tests.
6. e2e case and the affected-map lines.
7. Docs and pins; run the docs tests and the workspace tests.
8. The kc-approval-ui companion change (separate repository), after the core merge.
