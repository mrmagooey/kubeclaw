# v2 gateway-started subagent runs (`POST /v1/agent-runs`)

Status: approved r3 (auto-develop; coherent at round 2, r2 notes applied). Parent: `docs/specs/2026-11-21-v2-subagents.md` §9 F6
("gateway-started runs (also answers risk 114 for orchestrators)"); PROJECT-STATE risk 300 ("no runs started from the
gateway (so risk 114 stands for orchestrator capabilities)"). Risk 114 itself is "Tool Jobs are not /mcp targets"; this
design does NOT close it (a capability still cannot call a tool Job directly); it adds capability-started runs, whose
inner calls may include tool Jobs the operator put in the profile (G3). Risk 300 and 114 notes are rewritten to say so.

## 1. Request

User, verbatim: "Deliver all items in the suggested order"; item 3: "Gateway-started runs (POST /v1/agent-runs)".
Programme constraints: allow-only ceiling RBAC, identity pinned from context (here: the delegation claims, never the
request body), broker holds secrets, existing patterns, YAGNI.

## 2. Today (facts)

- Only the model starts runs (`kubeclaw/run_agent`, `kubeclaw/start_agent`). Capabilities reach the coordinator through
  the tool gateway with delegation tokens (claims `sub`, `via`, `mode` Turn/Task/Service, `turn_id`, `channel_instance`,
  `conversation_ref`, `agent_run`, `depth`, `exp`). `admit_session` checks depth (`KUBECLAW_GATEWAY_MAX_DEPTH` 3), mode
  liveness; `admit_target_gated` checks the live manifest `uses`, `policy.authorize` (audited, channel ceiling for Turn
  and Task), the per-turn nested budget (32) and quota. Refusals go through `refuse()` (audited, fail closed).
- Capabilities cannot create tasks through the gateway; there is no task status endpoint for capabilities.
- Per-call delegation TTL is 125 s (`delegation_ttl`), `/mcp` request deadline 125 s; the gateway has no whole-request
  timeout. Foreground runs need `&TurnDeps` and a visible tool list; `GatewayState` holds neither. `LiveTurns` holds
  only per-turn counters.
- A capability can already call LLMs directly (`/v1/messages`, `uses.llm`), not a coordinator-run tool loop.

## 3. Decision log

| # | Question | Options | Chosen | Why | Conf. |
|---|---|---|---|---|---|
| G1 | Which token modes and callers may start runs? | (a) Turn only; (b) Turn + Task; (c) all | (a) Turn-mode tokens only, and only `via = capability:<name>`; Task and Service modes and `via = tool:<name>` (tool Jobs) → `WrongKind`, checked first. | Turn mode carries the conversation, the user and the channel ceiling and its liveness is checked; tool Jobs are T3 and not in scope | high |
| G2 | Foreground, background or both? | (a) foreground (synchronous) only; (b) background only; (c) both | (a): the request blocks until the run ends and returns its result. Background deferred: its result would go to the MODEL (capabilities have no task result endpoint), not to the orchestrating capability; YAGNI. | Smallest surface that serves orchestrator fan-out | medium |
| G3 | Authorization and reach | (a) `agent:<profile>` only; (b) `uses.agents` + `agent:<profile>`; (c) (b) + `tool:kubeclaw/run_agent` | (c), three keys, all checked before anything is spent: the capability's LIVE manifest lists the profile in `uses.agents` (else `NotDeclared`); `policy.authorize(sub, Invoke, tool:kubeclaw/run_agent, channel, via)` AND `policy.authorize(sub, Invoke, agent:<profile>, channel, via)` (each audited; else `NotPermitted`) — the same effective authority as the model path, so a channel that denies delegation denies it for capabilities too. Passing attachments also needs `tool:kubeclaw/read_attachment` and `uses.attachments`. REACH: the run's tools are the profile's tools narrowed by the user's grants and ceiling, exactly as for a model-started run; they are NOT bounded by the capability's own `uses`. Listing a profile in `uses.agents` is therefore an operator decision that the capability may drive that profile's whole tool set with its own task text; the docs say so and tell operators to review the profile's tools first. Inner calls carry the starter: `TurnKind` stays `Copy` (`AgentRun{run}`); the starter is a new `TurnContext.started_via: Option<Arc<str>>` (None for model runs and ordinary turns); hook payloads of inner calls get an optional `agent_started_via: "capability:<name>"` (added as an optional property to the pinned on_tool_call / on_tool_result schemas, conformance fixtures and the guide); inner `AuthzRequest`s carry `via` as today for their own target, and the run row records the starter. | Equal authority to the model path; the operator key is explicit and reviewable; guards can act on the starter | medium |
| G4 | Limits | — | As a foreground model call: the TURN's agent slot (`consume_agent_slot(claims.turn_id)`, atomic under the LiveTurns mutex), one nested-call budget unit, the `agent_run` quota (principal + channel), the turn's inner semaphore (D8). A per-capability cap is not added: one capability can start at most `KUBECLAW_AGENT_MAX_PER_TURN` runs per turn, and only inside a turn whose model called it. Order (single source, also §4): permit → `authenticate` → `admit_session(..., needs_child_depth = true)` (parses `sub`, depth, liveness; refusals audited through `refuse()`) → mode Turn and `via = capability:` (else `WrongKind`) → nesting (`claims.agent_run` is Some → fixed text `subagent runs cannot start subagent runs`; `agent_run` exists only on Turn tokens and is propagated to child tokens) → body → `uses.agents` → one nested-call budget unit (`consume_budget`, taken in the gateway) → the three authorizations → attachments → `subscribe_end` + slot (one step) → quota (amended in implementation: the admission core has no hook between slot and quota, so the budget unit is taken before admission; the budget unit is refunded on an admission refusal (`Refused`, `Denied`, `BadRequest`, `Expired`, `Unavailable`), and requests that cannot succeed anyway are refused before it is taken (no launcher wired; a token window under 10 s), so a refused request spends none of the turn's 32; a started run, an ended turn and an internal failure keep the unit). Refusals before the slot spend nothing; a budget or quota refusal after the slot behaves exactly as on the model path (agent/mod.rs ~482-485), documented. | One budget per turn whoever starts the run | high |
| G5 | Deadline and cancellation | — | Deadline = `min(profile.timeout_seconds clamp 1..600, token exp − now − 15 s)` — with today's 125 s per-call token this caps a capability-started run at about 110 s whatever the profile says (documented, tested); a request whose remaining window is < 10 s is refused (`Expired`, nothing spent). The whole run is RACED against a turn-ended signal: `TurnCounters` holds a `watch::Sender<()>` dropped with the entry by `LiveTurnGuard::drop`; `LiveTurns::subscribe_end(turn_id) -> Option<watch::Receiver<()>>` is taken in the same locked step as the slot (`None` → `TurnEnded`, nothing spent), and `rx.changed()` returns `Err` when the turn ends (nothing is ever sent; `watch::Receiver` has no `closed()`); the handler `select!`s run vs signal vs deadline. Turn end or request drop drops the run future → the existing drop path finishes the row `cancelled` and records usage (D6). Waiting for the turn's inner semaphore is inside the deadline. | Never outlives the turn or the delegation; the capability keeps time to return its own result | high |
| G6 | How does the handler run a run? | (a) `Arc<TurnDeps>` in `GatewayState`; (b) a launcher trait object | (b): `GatewayState.agents: OnceLock<Weak<dyn AgentLauncher>>` (Weak: `TurnDeps` may reach gateway state; no Arc cycle). Startup order in the binary: build `TurnDeps` → build the launcher (holds `Arc<TurnDeps>`, kept alive by the binary) → `set` once (a second `set` is a startup error) → THEN the gateway listener serves. Unset or dropped → 503 `Unavailable`. The shared gateway test helper sets it. Context from claims: `principal = sub`, `channel_instance`, `conversation_ref`, `conversation` resolved as `attachments.rs` does, `turn_id = claims.turn_id`, `origin = not_direct`, `native_identity = None`, `kind = AgentRun{run, started_via}`. Visible tools: listed fresh for that context (as background runs do), then narrowed by the profile; cost bounded by the per-turn slot. | Keeps the gateway decoupled from TurnDeps; reuses the engine | medium |
| G7 | Request / response | — | `POST /v1/agent-runs` body `{profile, task, attachments?}` (same schema and limits as `run_agent`; unknown or duplicate keys refused; request body cap 64 KiB). 200 `{run_id, status, isError, content:[text block, resource_link…]}` = the run's `result_block` (header + report ≤ 16000 chars + ≤ 20 links), well within the `/mcp` result limits the capability must itself respect. Admission refusals → 403 `{"error":{"type":"permission_error","message":<fixed text>}}` with a deny audit row via `refuse()`; gateway refusals use the existing shape. Own permit pool `MAX_AGENT_RUN_REQUESTS = 8` with a per-capability sub-cap of 4 (try-acquire, 429 when full), separate from the 64 general permits, so long run requests cannot starve the run's own nested `/mcp` calls. | Mirrors the tools/call result shape | high |
| G8 | Files produced by the run | (a) forward to the user; (b) return files to the capability; (c) drop files, return links | (c): "deliveries" here are the user-audience file blocks the run's inner tools produced. They are dropped; the report gets the fixed line `[N file(s) not forwarded: runs started by a capability do not deliver files]`. Resource links (URIs only, no bytes) are returned in `content` as for any run. | No unguarded path to the user; links are references the capability could have fetched itself | high |
| G9 | Guards, approvals, notices, preview | — | Inner calls see `on_tool_call`/`on_tool_result` as any run, plus `agent_started_via`. No parent `on_tool_result` runs over the result: it goes to the capability (T2), whose own `tools/call` result is guarded by the parent turn as any capability result. Approval-gated tools stay excluded from runs. Inner notices: enqueued with the run's context (as background runs, D7). `agent_run.result_preview` stores the report text (≤ 2000 chars, no header), treated by the store, erasure and the admin view exactly like any run's preview; documented that no parent guard has rewritten it (the capability saw the same text). | Reuse; the guard boundary is the capability's own result | medium |
| G11 | Guards (hooks) starting runs | (a) allow; (b) refuse | (a): a guard is a capability called with a Turn-mode token; if the operator lists profiles in its `uses.agents` it may start runs from a parent-turn hook. A guard token minted for an inner call of a run carries `agent_run`, so it is refused by the nesting check (tested). Documented. | No special case; nesting closes recursion | medium |
| G10 | Recording | — | Migration `0075_agent_gateway.sql`: `agent_run.started_by TEXT NOT NULL DEFAULT 'model'` (`'model'`/`'capability'`), `started_via TEXT NULL`; `parent_tool_use_id` is `''` for capability runs (the column is NOT NULL). Admin run view shows both. Inner audit rows carry `agent_run_id` (existing) and the run row links the starter. | Operators can tell who started a run | high |

## 4. Design

- `crates/store`: registry manifest `uses.agents: Vec<String>` (validated like profile names, ≤ 20); migration 0075;
  `NewRun.started_by/started_via`.
- `crates/coordinator/src/gateway/agent_runs.rs`: handler: permit → `authenticate` → mode Turn → `admit_session(...,
  needs_child_depth)` → nesting check → body parse → `live_uses(via).agents` contains profile → resolve conversation →
  launcher.
- `turn/agent`: split `admit` into a shared core taking an `AdmitOrigin { Model{tool}, Capability{via} }` (the model
  path keeps `authorize_tool(run_agent)`; the capability path checks `uses.agents` in the gateway and uses
  `authorize_agent` with `via`); `AgentLauncher` impl runs `dispatch_foreground`-equivalent with the computed deadline
  and returns `result_block` plus status.
- `LiveTurns`: per-turn end signal (`subscribe_end`, watch sender dropped on deregistration).
- `TurnContext.started_via`; hook schemas `crates/proto/schemas/hook-on-tool-call-args.schema.json` and the on_tool_result schema gain optional `agent_started_via`; conformance fixtures.
- Fixed texts: `subagent runs cannot start subagent runs`; `[N file(s) not forwarded: runs started by a capability do not
  deliver files]`.

## 5. Testing

- Unit: body parse; deadline computation; manifest `uses.agents` validation.
- Integration (gateway tests with a live turn + fake LLM): happy path returns the report; `NotDeclared` without
  `uses.agents`; `NotPermitted` without `agent:<profile>`, without `tool:kubeclaw/run_agent`, and when the channel ceiling
  denies the tool but allows the profile (audited); Service/Task tokens and `via=tool:` refused; window < 10 s refused;
  N concurrent requests at a slot limit of 1 → exactly one runs; turn ends during a long inner call → `cancelled`
  promptly (race, not poll); inner hook payload carries `agent_started_via`; token from inside a run refused with the fixed text; per-turn slot shared with model-started runs (limit 1:
  model run then capability run refused); quota; turn ends mid-run → `cancelled`; request dropped → `cancelled`;
  files dropped with the line; admin view shows `started_by`/`started_via`; inner audit rows carry the run id.
- e2e: `capability_starts_a_subagent_run` (a reference capability calling the endpoint during a turn); docs pins.

## 6. Docs

Capability author guide (new section 5q "Starting subagent runs", and §1 `uses.agents`), ADMIN-API (manifest `uses`,
the endpoint, refusals, run view fields), INSTALL "Operating subagents", PROJECT-STATE (risk 300 updated: gateway runs
added, background not; risk 114 note; new residual risks), CHANGELOG.

## 7. Round notes

Round 2 (r2 → r3, coherent: true): G4/§4 single order with `admit_session` first; `started_via` on `TurnContext` (TurnKind stays Copy) and optional schema property; `subscribe_end` with the slot; slot-then-budget/quota behaviour as the model path; ~110 s effective cap; per-capability permit sub-cap 4; G11 guards.
Round 1 (r1 → r2): C1 risk 114 not claimed closed; C2 `via=tool:` refused; C3 reach stated as an operator decision with
review guidance, `agent_started_via` to guards and the row; C4 `tool:kubeclaw/run_agent` required too; C5 race on a
turn-end signal, 10 s floor, 15 s margin; C6 own permit pool, semaphore wait inside the deadline, concurrency test; C7 no
per-capability cap (bounded by the per-turn slot, argued); C8 G8 rewritten, links returned, files dropped; C9 Weak +
startup order + double set; C10 listing cost bounded; C11 preview treatment explicit; C12 size note; C13 order list.
