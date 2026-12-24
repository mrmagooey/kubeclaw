# Capability call timeout: 30 s to 120 s

- **Date:** 2026-11-12
- **Status:** approved (auto-develop coherence review, 2026-11-12)
- **Amended by:** `docs/specs/2026-12-24-v2-long-running-tools.md`: 120 s remains the default and the timeout of every request except a declared tool's `tools/call`.
- **Why:** a speech-to-text capability (`kubeclaw-capability-transcription`) needs up to about 2 minutes to transcribe a long
  voice note inside `kubeclaw.on_attachment`. The owner chose to raise the **global** capability call timeout rather than add a
  per-hook one, accepting that a hung capability can now hold any call (hook, tool call, gateway `/mcp` callee) for up to
  2 minutes and that per-call delegation tokens live 125 s.

## 1. Values

| Item | Before | After | Where |
|---|---|---|---|
| `CAPABILITY_CALL_TIMEOUT` (every coordinator -> capability HTTP request, body included) | 30 s | **120 s** | `crates/coordinator/src/capability/mod.rs` |
| `delegation_ttl()` (timeout + 5 s) | 35 s | **125 s** (follows) | same |
| Gateway `/mcp` whole-request deadline `MCP_REQUEST_DEADLINE` | 35 s literal | **`CAPABILITY_CALL_TIMEOUT + 5 s` = 125 s** (derived) | `crates/coordinator/src/gateway/mod.rs` |
| `hook_config.budget_secs` ceiling `MAX_BUDGET_SECS` | 30 | **120** | `crates/store/src/hook_config.rs` |
| `hook_config.budget_secs` default `DEFAULT_BUDGET_SECS` | 10 | 10 (unchanged) | same |
| Manifest schema `budget_secs` `maximum` | 30 | **120** | `crates/proto/schemas/manifest-capability.schema.json` |
| `LIFECYCLE_LEASE` | 150 s | **390 s** (= 3 x 120 s + 30 s, the existing invariant) | `crates/coordinator/src/lifecycle.rs` |
| `TASK_EVENT_LEASE` | 150 s | 150 s (unchanged; a new test pins `TASK_EVENT_LEASE >= MAX_BUDGET_SECS + 10 s`, because each delivery is wrapped in its budget) | `crates/coordinator/src/task/events.rs` |
| Capability conformance kit per-request timeout `REQUEST_TIMEOUT` | 30 s | **120 s** (the kit must not refuse what the coordinator accepts) | `conformance/capability/src/driver.rs` |
| Reference capability-auth-proxy `PROXY_TIMEOUT_SECS` default | 30 | **120** | `reference/capability-auth-proxy/src/proxy.rs` |

Unchanged on purpose: identity token TTLs (`CAPABILITY_TOKEN_TTL`, `LIFECYCLE_TOKEN_TTL`, 60 s; checked when a request arrives,
so a call that starts inside the TTL is unaffected); the tool conformance kit's 30 s (a tool Job run timeout); the gateway
`BODY_READ_TIMEOUT` (30 s, pre-auth body read); `DEFAULT_PREPARE_TIMEOUT` (30 s, bounds verification only, no hook runs in it);
the broker `DYNAMIC_READ_TIMEOUT` (60 s gap between reads from a dynamic or public broker entry: a stall guard on a different hop);
the shutdown drain (20 s, bounded by the 30 s pod grace period). No configuration knob is added.

## 2. Behaviour change

- A capability that does not answer is now given up on after 120 s instead of 30 s, on every path: turn tool calls, turn hooks
  (bounded first by their own `budget_secs`, default 10 s), lifecycle and task-event deliveries, gateway `/mcp` callees, probes'
  `tools/call` paths that use the shared client. The prober's own 5 s probe timeout is unchanged.
- `budget_secs` 31..=120 is now accepted by the admin PUT and the schema; 121 is refused with
  `hook_config budget_secs for <hook> must be 1..=120`.
- A gateway `/mcp` request now returns 504 `timeout_error` after 125 s instead of 35 s.
- A lifecycle row whose delivery worker died is re-leased after 390 s instead of 150 s.
- Shutdown still drains for at most 20 s: a call in flight longer than that is cut at exit, as before.

## 3. Documentation

Every statement of these values is updated: `docs/capability-author-guide.md` (30 s per request, 35 s `/mcp` deadline and
delegation token, `budget_secs` 1 to 30, "work that can take longer than 30 s belongs in a background task", the 504 rows, the
auth-proxy `PROXY_TIMEOUT_SECS` rows, and a new sentence that a dynamic or public broker entry cuts an upstream that is silent
for 60 s, which a capability's own budget does not override), `docs/capability-server-guide.md`, `docs/ADMIN-API.md`,
`docs/channel-adapter-guide.md`, `docs/PROJECT-STATE.md` (current-state statement of the delegation TTL). The docs pin tests that
assert these texts move in lock-step. `CHANGELOG.md` gets one `### Changed` entry. Historical specs and plans are not edited.

## 4. Tests

- Unit and integration: every test pinning 30/35/31 for these values moves to 120/125/121; a new invariant test for
  `TASK_EVENT_LEASE`; the gateway deadline test asserts the derivation; the auth-proxy default test asserts 120.
- End to end: `e2e/tests/attachment_hook_contract.rs` gains a test in which echo, registered with dotted
  `kubeclaw.on_attachment`, `hook_config` `{"mime": ["audio/*"], "budget_secs": 40}`, receives an audio attachment named
  `sleep-35`, sleeps 35 s and answers; the turn completes with echo's report (under the old 30 s client timeout it failed).
  `e2e/gate/affected.map` maps `crates/coordinator/src/capability/*` and `crates/store/src/*` to `attachment_hook_contract`.
- Docs pin tests updated as above.
- Verification before merge: whole workspace (`scripts/test.sh`), the conformance kits, `e2e/gate.sh --tier affected main`,
  then `e2e/gate.sh --tier full` (the schema and the store are shared foundations).
