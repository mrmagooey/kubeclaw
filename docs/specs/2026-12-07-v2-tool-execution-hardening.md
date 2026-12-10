# v2 tool-execution hardening programme

Status: approved design (auto-develop; coherence review passed in round 2 after one revision). Date 2026-12-07. Base: `main` @
`67eb2d2b`. Integration branch `programme/tool-exec`; each cycle branches from it and merges back `--no-ff` after its tests and its
two review stages. Merging `programme/tool-exec` into `main` and pushing is the maintainer's act.

## 1. Problem

A review of the workload gateway and tool execution (2026-12-07) found:
- **`/mcp tools/call` differs from the turn loop.** It dials capabilities the circuit breaker marks unreachable. It never validates
  arguments against the tool's schema, including guard rewrites. Nested calls outlive the turn or task they serve. The gateway
  records no metrics, and nested calls produce no activity events.
- **Nested calls escape the caller's narrowing.** A subagent profile's tool list and a tool-call API key's `tool_scope` do not bound
  what a capability reaches through `/mcp` on that run's behalf.
- **One gateway permit pool (64, try-acquire) is shared by every route.** One busy workload can starve every other workload's LLM
  calls, and entry hops can starve inner hops.
- **Foreground tool Jobs and their token Secrets survive a coordinator crash.** They have no TTL and no ownerReference. A workspace
  without attachments has no size limit.
- **`structuredContent`, `outputSchema`, `title` and `annotations` are dropped on every path.** This is despite the gateway
  advertising MCP 2025-06-18.
- **Gated nested calls are always refused, even with a user present.** Output rules never apply to results returned to a calling
  capability.

## 2. Decisions

The decision log below (the record of the coherence review) is normative. Numbers are cited by cycle plans and code comments.

### Programme
| # | Decision |
|---|---|
| P1 | Seven cycles on `programme/tool-exec`: C1 Job hygiene, C2 gateway parity, C3 reach narrowing, C4 permit pools, C5 structured results, C6 nested output rules, C7 nested approvals. C7 is last and may slip without harming the rest. |
| P2 | Pre-0.1.0: breaking changes are allowed. The cycle that makes a change also updates the docs, CHANGELOG, INSTALL (risks), ADMIN-API, OpenAPI, the author guides and every sibling client that renders the changed data. |

### N1. Order of checks on `/mcp tools/call` (the target after C7)
1. Read the body; authenticate (the pre-auth pool, C4); the route pool permit (C4).
2. `admit_session`: depth, mode, liveness.
3. Live `uses` declared; name resolution; reserved-hook check; manifest; `allow`.
4. **Check phase** (`admit_target` split into check and charge, C2): declared, target known, `authorize` (audited).
5. Run and key scope (C3) — after `authorize`, so a scope refusal reveals nothing an authorize denial would not.
6. Breaker (C2-1).
7. Tool resolution by listing and the argument schema (C2-3).
8. **Charge phase**: nested budget (turn and task), `tool_invocation` quota.
9. `on_tool_call` guards, then the argument schema again after a rewrite.
10. Approval: static gate or guard ask. Before C7 this is today's refusal. The static refusal moves from inside `admit_target_gated`
    to this step in C2, after the charge, as on the turn path, where the quota is taken before guards (gap 1 D15).
11. Dial, under the cancel watch (C2-4).
12. Structured-content validation (C5).
13. Nested output rules (C6).
14. Activity and metrics (C2) on every exit from step 4 on.

Refusals before step 8 spend no quota and no nested budget. Refusals from step 9 on spend both, as on the turn path.

Amended 2026-12-07, during C2:
- **When no prompt is possible**, the static approval gate is refused right after the charge (step 8) and before the guards (step
  9), so guard capabilities never see the arguments of a call that cannot run. That covers every call before C7, and after C7
  every call that is not in a turn with a user present. A guard ask is still decided after the guards.
- **A live turn whose nested budget is spent** may still trigger one cached listing (step 7) before the charge refuses it.
- **Listing failures** are remembered for 2 s, and a wait for another caller's listing is bounded by the 4 s listing deadline
  (C2-3).

### C1 — foreground Job hygiene
| # | Decision |
|---|---|
| C1-1 | Foreground Jobs get `ttlSecondsAfterFinished: 300` and the label `kubeclaw.io/source: foreground` (operator visibility). |
| C1-2 | The foreground token Secret is created after the Job and owned by it, with the background pattern: `ownerReferences` with the Job's uid from the create response, `controller: false`, no `blockOwnerDeletion`. The pod waits on its secret volume until the Secret exists. |
| C1-3 | No startup sweep. INSTALL records three limits: (a) cleanup relies on the TTL-after-finished controller (on by default); (b) a crash between the Job create and the Secret create leaves a pod waiting on the missing mount until `activeDeadlineSeconds`; (c) a Job stuck terminating is a cluster fault no sweep fixes. Several coordinator replicas may run, so an unconditional sweep is unsafe. An age-gated sweep would catch nothing that the TTL misses. |
| C1-4 | The workspace emptyDir always gets a `sizeLimit` of the attachments' total plus 1 MiB (1 MiB with no attachments), as the scratch spec states. Requests equal limits, as today. |

### C2 — gateway parity
| # | Decision |
|---|---|
| C2-1 | `/mcp tools/call` checks `health.is_unreachable(y)` at N1 step 6. If it is unreachable, the result is a JSON-RPC isError result with the fixed text `capability unavailable`, plus an audited refusal with reason `capability_unavailable`. No quota and no nested budget are spent. |
| C2-2 | The turn dispatch of a capability tool checks the breaker before minting or dialling. If the capability is unreachable, the call returns an error result with typed failure `CapabilityUnavailable` and is audited `capability_unavailable`. The quota unit the turn path already took is spent, by the existing order. |
| C2-3 | `verify_pinned_tool` becomes `resolve_listed_tool`, used for every call. It lists with the identity `tools/list` uses for the target and applies `admit_capability_tools` under the capability's policy.<br><br>An in-process cache serves the listing:<ul><li>keyed by (capability, principal, epoch). The epoch changes on registration (a new or changed manifest, the endpoint included), not on a health transition, so a listing is reused across health transitions within its TTL;</li><li>TTL 10 s, single-flight per key, bounded entries, expired entries swept when a new one is created;</li><li>a pinned tool always bypasses the cache.</li></ul>Each listing outcome is recorded as a health observation (`Source::Listing`).<br><br>Outcomes:<ul><li>tool absent from a complete listing → isError `tool_unknown`, audited;</li><li>listing error, timeout (`LIST_TOOLS_DEADLINE`) or an incomplete listing without the tool → isError `could not verify the tool definition`, audited `tool_unverified`;</li><li>a pinned tool that fails → `tool_pin_unverified` as today.</li></ul>Arguments are checked with the turn path's `ArgsCheck` against the listed `input_schema`, and again after a guard rewrite. A failure is an isError result with the turn path's message, audited `invalid_arguments`.<br><br>Cost: an uncached call adds one MCP session handshake plus a listing round trip. |
| C2-4 | Turn-mode delegations, including agent runs, which are turn mode under the run's registered turn id, race the dial against `live_turns.subscribe_end(turn_id)`. Task mode polls `running_task` every 5 s, so a cancel may be noticed up to 5 s late. Service mode has no watch.<br><br>When the turn or task ends, the dial future is dropped; the existing `SessionGuard` sends `notifications/cancelled`. The answer is isError `capability call cancelled: the turn ended`, metric outcome `cancelled`. |
| C2-5 | Metrics, registered in `metrics.rs`:<ul><li>`kubeclaw_gateway_requests_total{route,outcome}`;</li><li>`kubeclaw_gateway_request_seconds{route}` (histogram);</li><li>`kubeclaw_gateway_in_flight{pool}` (gauge, from C4; until then the single pool `all`);</li><li>`kubeclaw_gateway_tool_calls_total{capability,outcome}`;</li><li>`kubeclaw_gateway_tool_call_seconds{capability}`.</li></ul>`route` ∈ {mcp, messages, chat, embeddings, attachments, exchange, tasks, task_self, agent_runs}. `outcome` ∈ the `Reason` wire codes ∪ {ok, callee_error, cancelled}. `capability` is registry-bounded. No user, rule or tool-argument label. |
| C2-6 | Turn-mode delegations, including agent runs, and task-mode delegations whose task has a turn context publish `tool.started` / `tool.finished` for each admitted nested call (from N1 step 8 on):<ul><li>`call_id = "gw-<uuid>"`, `call_index: None`;</li><li>a new optional field `via` = the calling workload (`capability:<name>` or `tool:<name>`);</li><li>details under the existing caps;</li><li>`filtered` from C6 (`none` until then);</li><li>`refused_by` for refusals from step 9 on.</li></ul>Service-mode nested calls publish nothing (documented). kc-approval-ui's activity page shows `via` when present. |

### C3 — reach narrowing
| # | Decision |
|---|---|
| C3-1 | When `claims.agent_run` is set, load the run row. Unless it is a tool-call run (reserved profile `kubeclaw-tool-call`), the qualified `Y__raw` must be in the run's stored `effective_tools`; otherwise the call is refused `outside_run_scope` (403, audited).<br><br>`effective_tools` is computed from the parent's visible tools (`turn::agent::effective_tools`), so the check is transitive through the run lineage.<br><br>Consequences, documented:<ul><li>Selecting Y for a capability to call also makes Y visible to the model in that run.</li><li>A Y the run could not see — not granted, health-omitted, approval-unreachable — is unreachable through `/mcp` from that run.</li></ul>In `enforce` mode, `tools/list` hides tools outside the scope. |
| C3-2 | If the run row has `api_key_id` and that key has a `tool_scope`, `Y__raw` must be in it by exact match (the start check's `scope.contains`); otherwise it is refused `outside_key_scope`.<br><br>Tool-call runs are exempt from C3-1 but subject to C3-2. A key without `tool_scope` leaves nested calls bounded by the user's grants and channel ceiling, as today. CHANGELOG and INSTALL carry a migration note for scoped keys. |
| C3-3 | Rollout switch `KUBECLAW_GATEWAY_RUN_SCOPE=enforce\|audit` (default `enforce`; strict parse). `audit` writes the would-be refusal's audit row with reason `<reason>_audit` and lets the call through. In `audit` mode `tools/list` does not hide anything. |
| C3-4 | Agent-profile `PUT` returns advisory `warnings`. Each names a capability that the profile's items select whose live `uses.capabilities` has tools no item selects (a capability-level check with `item_matches` on `<Y>__*`). It never blocks. |

### C4 — permit pools
| # | Decision |
|---|---|
| C4-1 | Two levels, all try-acquire (nothing waits on a permit).<br><br>**Pre-auth pool** `KUBECLAW_GATEWAY_MAX_PRE_AUTH`, default 64, covering every route except agent runs (which keep their own pool):<ul><li>held while the body is read and the token is verified;</li><li>released when the route-pool permit is taken.</li></ul>**Route pools**, chosen after authentication:<ul><li>`llm` (messages, chat, embeddings), default 48;</li><li>`mcp` (/mcp with delegation depth 1), default 32;</li><li>`mcp_nested` (/mcp with depth ≥ 2), default 16;</li><li>`other` (attachments, exchange, tasks, task_self), default 16.</li></ul>Env `KUBECLAW_GATEWAY_MAX_IN_FLIGHT_{LLM,MCP,MCP_NESTED,OTHER}`.<br><br>Memory, documented per route: LLM routes buffer at most `max_response_bytes` (ceiling 16 MiB) each, so the worst case is 48 × 16 MiB = 768 MiB. `/mcp` results are capped at 1 MiB and request bodies at 4 MiB. |
| C4-2 | Per-`via` sub-cap in each route pool, `KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_{LLM,MCP,MCP_NESTED,OTHER}`, defaults 16/8/8/8. It is implemented by generalising `AgentRunPermits`. A full pool or cap returns 429 `concurrency_cap` with `Retry-After`, as today. A route permit is held for the whole request, including a C7 approval wait (documented). |

### C5 — structured results
| # | Decision |
|---|---|
| C5-1 | `McpTool` gains `title`, `output_schema` and `annotations` (as JSON, verbatim). `CallResult` gains `structured_content`.<br><br>On the turn path — turn, agent run and tool-call API, which share dispatch — a result with `structuredContent` and no text block gets one text block with its compact JSON. The model, output rules and `on_tool_result` see `content` only. `structuredContent` is not stored in the transcript beyond that rendering.<br><br>The tool-call API result is the rendered `content`, as today. |
| C5-2 | `structuredContent` present and invalid against the listed `outputSchema` → isError result `tool returned structured content that does not match its output schema`, typed `CapabilityError`. Missing although an `outputSchema` was listed → WARN log and the result passes through (lenient). CHANGELOG note. |
| C5-3 | Gateway `tools/list` forwards `title`, `outputSchema` and `annotations`. `tools/call` forwards `structuredContent` after C5-2 validation. The admin tool surface records `title` and `annotations`. |
| C5-4 | Annotations are untrusted hints. No approval or parallelism decision reads them (recorded under "not built"). |

### C6 — nested output rules
| # | Decision |
|---|---|
| C6-1 | Each output rule gains `apply_to_nested` (default false), carried through the migration, admin API, CLI and OpenAPI. Enabled rules apply to every `/mcp tools/call` result before it is returned, in all delegation modes, against the rule's tool pattern on `Y__raw`:<ul><li>text blocks are filtered as on the turn path;</li><li>string leaves of `structuredContent` are redacted the same way;</li><li>a withhold replaces the whole result with the fixed text and drops `structuredContent`.</li></ul>Hits are audited with source `gateway`, the rule metrics count them, and activity `filtered` is set. Rule names never appear in the result. |

### C7 — nested approval prompt
| # | Decision |
|---|---|
| C7-1 | **When:** a statically gated or guard-asked nested call prompts only when all of the following hold. Otherwise it is refused as today.<ul><li>The delegation is turn mode.</li><li>Its live turn, same turn id AND epoch, is an Inbound turn with a user present (the existing P1 predicate).</li></ul>**Mechanism:** `GatewayState` gains `Weak<dyn GatewayApprover>`, set once like the agent launcher and implemented over `TurnDeps`. It runs the Wait branch of `approval_gate`: structured approval row, channel prompt, approval UI and SSE, audit, activity `approval.created` / `approval.resolved`. |
| C7-2 | **Keying:** every nested approval is keyed per call (the exact arguments digest), never per tool. The turn's in-memory repeat-declined memory is neither read nor written. The row's `tool` is the qualified `Y__raw` and its `source` is `gateway:<via>`. A decision can never apply to another caller, tool or argument set. |
| C7-3 | **Bounds:**<ul><li>The wait starts once the per-turn approval lock is held. It lasts `min(approval timeout, delegation exp − now − 10 s)`; under 15 s, the call is refused `cannot_wait` without prompting.</li><li>After the wait, the turn must still be live at the same epoch.</li><li>The C2-4 cancel watch covers the wait. A turn end or the caller abandoning the HTTP request drops it, and the pending approval is cancelled by the gate's existing drop path.</li><li>Several prompts in one turn queue on the lock; a late one may get `cannot_wait` (documented).</li><li>Quota and nested budget were spent at N1 step 8, so a declined prompt still costs them.</li></ul> |

### C8 — guards on service-mode calls (added 2026-12-08)
Request: "I want the guards attached to the service principal". This closes the mandatory-hook spec's remaining hole (`2026-10-30-v2-mandatory-hook-coverage.md` D9 and §4.10, hole 1): service-mode `/mcp tools/call` (a capability acting as itself, principal `svc:<capability>`) now runs `on_tool_call` guards.

| # | Decision |
|---|---|
| C8-1 | **Attachment:** the same rules as a user. An `all`-scope guard always judges a service call. A `granted` guard judges it when `svc:<capability>` holds `invoke capability:<guard>` through a role binding. No new hook config. |
| C8-2 | **Phase:** `on_tool_call` on `/mcp` only. `on_tool_result` on nested results (not built for turn mode either; C6 output rules cover nested results) and `/v1/messages` stay unguarded. |
| C8-3 | **Rollout:** env `KUBECLAW_GATEWAY_SERVICE_GUARDS=on\|off`, default `on`, read once when the gateway state is built. `off` restores the old skip for service mode (no guard is dialled and no `guard_hops_required`; the `guard_chain_too_deep` limit still applies), and the coordinator logs a WARN at startup. It is a temporary escape hatch, documented as such. |
| C8-4 | **Payload:** `turn_kind` stays `gateway` (the args schema's enum is closed). A guard tells a service call apart through its identity token: a `svc:` principal, an empty channel, and no `channel_verified`. |
| C8-5 | **Identity and delegation:** a subject with no channel gets `ClaimsContext::Service` identity tokens. A `granted` guard gets a `mint_child` of the service delegation; an `all` guard gets its own `service_delegation`. |
| C8-6 | **Scope check:** `GuardSubject`'s channel becomes `Option`. For a service subject the `granted` check authorizes with `channel: None, via: None`, and no `""` channel reaches any authorization. |
| C8-7 | **Verdicts:** deny or a closed failure is `guard_refused`. A rewrite is schema-checked (N1 step 9) and then dialled. `ask` is refused with the workload text, a `workload_call` audit row and code `approval_required`. |
| C8-8 | **Audit id:** `service:<capability>`, taken from `via = capability:<name>`, which every service token carries. If `via` lacks that prefix, the call is refused, never audited with `""`. The id also appears on service-mode approval-refusal rows. |
| C8-9 | **Guard hops (loop bound; the user chose a hop limit):**<ul><li>Every delegation minted for a guard's hook call (an `all` guard's `service_delegation`, a `granted` guard's child) carries a signed claim `guard_hops = n + 1`, where `n` is the judged call's own `guard_hops` (absent counts as 0).</li><li>A guard's in-hook calls with that delegation are guarded normally.</li><li>A call whose `guard_hops` is above `MAX_GUARD_HOPS = 2` is refused before any guard runs, with `guard_chain_too_deep`.</li><li>A service-mode call, or a call on a task delegation fetched with its own service token (task mode, depth 1, `capability:` via), from a capability that declares an `on_tool_call` hook (any scope), made with a token that has no `guard_hops` claim (its persistent or exchange service token, or that task delegation), is refused 403 `guard_hops_required`. Guards must call through the delegation they were handed. A guard's background calls with its own service token are refused (CHANGELOG, upgrade note).</li><li>The self-skip stays (a guard never judges its own call).</li></ul> |

### C9 — gateway review fixes (added 2026-12-08)
A gap review of the gateway after C8 (requested by the user: "identify any gaps with the gateway system, and fix any high priority issues") found no P0. It found two P1s (G1, G2) and one small security-relevant P2 (G3), which this cycle fixes. The other findings (G4 to G15) are listed under "Not built".

| # | Decision |
|---|---|
| C9-1 (G1) | **Per-caller caps on the task completion and output semaphores:**<ul><li>`POST /v1/tasks/:id/complete`: at most **2** concurrent completions per `via`, out of the global 4.</li><li>The caller check (`admit_caller`) and the task-row lookup run BEFORE a permit is taken, so a caller with no matching task never holds one.</li><li>Tool-Job output uploads (`task_self.rs`): at most **1** concurrent upload per task, out of the global 2.</li><li>Over the cap gives the route's existing busy refusal (`429 concurrency_cap` with `Retry-After: 1` for completions, `503 output_busy` for output).</li></ul> |
| C9-2 (G2) | **User status on every delegated request:** `admit_session` checks the delegated user's status (`principal_is_active`) for turn mode and for capability-source task mode, as job-source tasks already do. A disabled user gives `403 principal_disabled` on every gateway route, attachments included. |
| C9-3 (G3) | **Task routes take only the capability's own service token:** `/v1/tasks/...` (`check_kind_and_via`) requires `depth == 1` and `sub == svc:<capability named by via>`. The task delegation it mints stamps the epoch read from that service principal, not `claims.epoch`. A child token derived from another capability is refused `403`. |

## 3. Not built
- **Gateway review findings G4 to G15 (C9).**
  - G4: LLM proxy calls are not cancelled when the turn ends.
  - G5: `tools/list` is uncached and uncharged, with unbounded fan-out.
  - G6: the listing cache keeps entries until the count bound.
  - G7: `/v1/messages` forwards provider-side tools.
  - G8: refusal audit rows are not rate-limited.
  - G9 to G15: minor items.

  See risk 500 and `docs/specs/2026-12-10-v2-gateway-gaps.md`, which closes them.
- **Guards on `on_tool_result` for nested results, and on `/v1/messages`, in service mode (C8-2).**
- **Annotation-driven approval or parallelism (C5-4).** A server can drop a hint, so a hint is no gate.
- **A startup or age-gated sweep of foreground Jobs (C1-3).**
- **A separate `nested_tools` profile field (C3-1).** `<cap>__*` expresses "and its dependencies".
- **Prompts for nested calls in task mode, service mode, background runs or user-less foreground runs.** These keep the refusal. This includes a nested call made from inside an agent run (a foreground run's own approvals route to the root turn's gate through the run's sink; wiring the gateway into that path is not built), which stays refused (risk 498).
- **Output rules over service-mode results returned by a capability's own model calls (`/v1/messages`).**

## 4. Testing

Each cycle adds unit tests beside the code and integration tests (Postgres, the coordinator `tests/` directory). e2e runs on the
minikube harness (`KUBECLAW_E2E_PROFILE=kubeclaw-e2e`). The cycle e2e targets:
- **C1:** Job, Secret and workspace shape on a live cluster; a Secret is deleted with its Job.
- **C2:** breaker refusal, invalid arguments, the cancel on turn end, and metrics on `/mcp`.
- **C3:** a narrowed run refused, and `audit` mode letting the call through.
- **C4:** a per-caller 429.
- **C5:** a structured tool through the turn and the gateway.
- **C6:** a nested redact and a nested withhold.
- **C7:** a nested approval approved and denied through the channel.
- **C8:** a service-token caller denied by an `all` guard, and a guard's own-token call refused `guard_hops_required`.

At the end of each cycle: a chunked workspace test run, the no-cluster e2e set (`e2e/gate/no-cluster.txt`) and the affected cluster
tiers. The full sharded gate runs on `programme/tool-exec` before it is offered for merge.

## 5. As built

- [x] **C1** to **C6** are merged on `programme/tool-exec` (see the CHANGELOG entries under 0.1.0, "Operator changes").
- [x] **C7, nested approval prompt** (`crates/coordinator/src/gateway/nested_approval.rs`, `GatewayApprover` in `gateway/mod.rs`, implemented by `TurnAgentLauncher` over its `TurnDeps` in `turn/agent/launcher.rs`; the gate's tail is `turn::prompt_and_wait`).
  - The approval `source` is `{"kind": "gateway", "capability": "<callee>", "caller": "<claims.via>"}` (refines C7-2's `gateway:<via>`); `reasons` are `approval_tools` and one `guard_ask` per asking guard; the recorded `required` resource is the callee's `capability:<name>`.
  - A prompt is possible only for a turn-mode delegation outside an agent run whose live turn registered an approval context (`user_present` and no agent run) at the delegation's epoch, with an approver wired and a readable token expiry.
  - The static gate runs after the guards when a prompt is possible (N1 amendment); the user decides on the arguments as they will be dialled.
  - Prompt time is outside `/mcp`'s 133 s overall request deadline: the deadline is stretched by the wait the prompt allows and released to the time it took. The stretch only matters for a token longer than 133 s; with the default 125 s token the wait is capped by the token (about 115 s) anyway.
  - Prompt-spam bound (controller ruling): a turn-scoped nested decline memory keyed `(caller via, qualified tool, canonical post-rewrite arguments)` (kept in `LiveTurns` beside the approval context; a decline or expiry is remembered, an approval is not) refuses an identical call without a prompt, and at most `MAX_NESTED_PROMPTS_PER_TURN` = 8 prompts are shown per turn (the 9th is `too_many_approvals`). Both are checked before the per-turn lock.
  - Not built: prompts for nested calls from inside agent runs (risk 498).
- [x] **C8, guards on service-mode calls** (`crates/coordinator/src/gateway/mcp.rs` `guard_phase`, `guard_hops_gate`, `gateway_guard_ids`; `gateway/mod.rs` `service_guards`; `turn/hooks.rs` `GuardSubject`; `crates/broker/src/token.rs` `guard_hops`; risk 499).
  - The switch is `GatewayState.service_guards`, read once in `GatewayState::try_new` from `KUBECLAW_GATEWAY_SERVICE_GUARDS` (`on` default, `off`, anything else fails startup; `off` logs a WARN).
  - A service call runs `run_mcp_guards` with principal `svc:<capability>`, no channel, audit id `service:<capability>` (from `claims.via`; a `via` without the `capability:` prefix is refused `invalid_token` and audited as such, never as `""`).
  - `guard_hops` is an `Option<u8>` signed claim, omitted from a token that has none. Every hook delegation carries judged hops + 1; `mint_child` and the task delegation minted from a service token (`gateway/tasks.rs`) copy the claim, so a guard cannot reset its chain through a task. `MAX_GUARD_HOPS` = 2: a call with more is refused `guard_chain_too_deep` (an `isError` result, audited `guard_chain_too_deep`, counted as a tool exit) after the check phase and before the charge and any guard.
  - `guard_hops_required` (new `Reason`, 403 `permission_error`, audited) is `guard_hops_gate` in `tools_call_steps`, right after `admit_session`: service mode, or task mode with depth 1 and a `capability:` via (the shape of a task delegation fetched with the capability's own token; a job-derived child at depth 2 is not gated), switch on, `claims.guard_hops` is `None` and the caller's manifest declares `on_tool_call` in either spelling (any scope). Closing the task path (fix round 1) means a guard's own token -> task delegation -> task-mode call is refused too; turn mode is not gated. Fan-out is recorded in risk 499. Residual: the hop bound covers calls made through delegations; a non-guard callee that ignores its handed delegation and calls `/mcp` with its own service token starts a fresh chain (only capabilities declaring `on_tool_call` are refused for that), so a loop through a cooperating non-guard callee is bounded only by quotas, permits and `budget_secs`.
  - A `granted` guard with no role binding for the service principal is not dialled; a channel-less subject authorizes with `channel: None, via: None` and mints `ClaimsContext::Service` identity tokens.
  - Not built: C8-2's other phases. The pre-C8 stale "`/mcp` rewrites are not re-validated" notes are corrected in the mandatory-hook spec, PROJECT-STATE and `turn/hooks.rs`.
- [x] **C9, gateway review fixes** (`crates/coordinator/src/gateway/tasks.rs`, `task_self.rs`, `mod.rs` `admit_session` and `require_active_principal`; risk 500).
  - C9-1: `complete_run` now runs `check_kind_and_via`, `admit_caller` and the task-row lookup before any permit; then a per-`via` count (`GatewayState.completion_per_caller`, a `ViaCounter`, `MAX_COMPLETIONS_PER_CALLER = 2`), then the global semaphore (4), then the body read. A caller with no such task gets the 404 and holds nothing. Output chunks and `finish` take a per-task count (`output_per_task`, `MAX_OUTPUT_UPLOADS_PER_TASK = 1`) before the global 2; over either cap is the route's existing refusal.
  - C9-2: `admit_session` calls `require_active_principal` for turn mode and for every task source (the job-source branch's own check moved into it), so a disabled or pending user is refused `403 principal_disabled` on every gateway route, audited like the service-principal refusal. On `/mcp` this now happens at admission, before `authorize()`, so the refusal is `principal_disabled` where it used to be `not_permitted`.
  - C9-3: `check_kind_and_via` additionally requires `claims.depth == 1` and `claims.sub` equal to `service_principal_id(<capability in via>)`; otherwise the existing `403 wrong_kind` is returned (audited under `task-probe:<capability>`). `delegation_run` stamps the epoch from `service_principal_state` of the capability, not `claims.epoch`. The C8 `guard_hops` copy is unchanged, and an `all`-guard hook delegation (depth 1, `sub = svc:<guard>`) still passes.
  - Cost: the task completion, progress and delegation routes now do one service-principal read and the task-row read before the body, so a malformed body from a caller with a valid token and a real task is the same 400 but costs two queries first.
