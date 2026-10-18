# v2 request `_meta` on capability `tools/call` (forgejo #95, #116)

Status: approved by the maintainer in chat (2026-10-17: "Fix the remaining open issues", designs approved, run autonomously).
Branch `feat/tool-call-meta` off `v2` @ `a176b5a7`.

## 1. Problem

- **#95.** `tools/call` carries only `{name, arguments}` (`crates/coordinator/src/capability/mcp.rs`, `call_tool_with_meta`,
  `let params = json!({ "name": tool, "arguments": arguments })`). A capability has no turn id or per-call id, so it cannot
  dedupe a retried write or join its logs to coordinator audit rows. The capability guide tells authors to make tools
  idempotent without giving them a key.
- **#116.** The only size control is the coordinator-side `MAX_RESPONSE_BYTES` (1 MiB, mcp.rs) that fails the whole call
  with `capability response from <endpoint> exceeded 1048576 bytes; aborting to bound memory`. A capability cannot learn
  the budget, and there is no standard way to say "I truncated". Separately, what the model actually sees is bounded far
  lower by the render cap (`turn/context.rs` `render_budget_chars(window) = window/8 * CHARS_PER_TOKEN`, divided by the
  tool-result group size; about 100 000 chars for a 200k window and one call).

## 2. Decision

The coordinator sends `params._meta` on every capability `tools/call`. All keys are under the existing `kubeclaw/` prefix
(precedent: `kubeclaw/task` in result `_meta` and in `notifications/cancelled`).

| Key | Type | Sent by | Meaning |
|---|---|---|---|
| `kubeclaw/turn_id` | string | turn loop, hooks, gateway nested `/mcp` (when the delegation carries one) | the turn's id, as in `TurnContext.turn_id` and `authz_audit.turn_id` |
| `kubeclaw/tool_use_id` | string | turn loop only | the model's `tool_use` block id for this call; stable for this call, and the idempotency key authors should use (with `turn_id`) |
| `kubeclaw/max_response_bytes` | integer | turn loop only | advisory: `min(MAX_RESPONSE_BYTES, render_budget_chars(window) / group_size)`. Content above it will not reach the model in full |

Rules:

1. A key whose value is unknown is **omitted**, never sent as null or empty. When no key applies, `_meta` is omitted.
2. Hooks send `kubeclaw/turn_id` only. The gateway's nested `/mcp` sends `kubeclaw/turn_id` from the inbound delegation's
   `turn_id` when present, and nothing otherwise. Neither sends `tool_use_id` or a budget. A caller-supplied `_meta` on
   the nested request is NOT forwarded (the coordinator builds `_meta`; a capability cannot spoof another's ids).
3. The identity token is unchanged (no new claims).
4. **Truncation marker.** A successful result may carry `_meta["kubeclaw/truncated"] = {"omitted_bytes": <non-negative
   integer>}`. When the turn loop sees it on a successful (`isError` false) result, it appends one text block to the
   result content the model sees: `[output truncated by the capability: <N> bytes omitted]`. A malformed value (not an
   object, missing or non-integer or negative `omitted_bytes`) is ignored with a `debug` log; it never fails the call.
   The appended block counts toward the render cap like any other text. Hooks and the gateway ignore it (they already
   drop result `_meta`). The existing `kubeclaw/task` handling is unchanged and independent.
5. **Hard cap message.** The 1 MiB abort stays. Its error text becomes:
   `capability response from <endpoint> exceeded <MAX_RESPONSE_BYTES> bytes; aborting to bound memory (the limit is
   <MAX_RESPONSE_BYTES> bytes: request less or paginate)`. The model already sees `capability tool <name> failed: <e>`.

## 3. Code shape

- `crates/coordinator/src/capability/mod.rs`: a new `pub struct CallContext { pub turn_id: Option<String>, pub
  tool_use_id: Option<String>, pub max_response_bytes: Option<usize> }` (`Default`, `Clone`, `Debug`) with a method that
  renders the `_meta` object (or `None` when empty). `CapabilityClient::call_tool` and `call_tool_with_meta` each gain a
  trailing `call: &CallContext` parameter. Every implementation (HttpMcpClient, FakeCapability, and the test impls) and
  every call site is updated; test call sites pass `&CallContext::default()` unless they assert on `_meta`.
- `capability/mcp.rs`: `call_tool_with_meta` builds params as `{name, arguments}` plus `_meta` when `call.meta()` is
  `Some`. The hard-cap message changes per rule 5.
- `FakeCapability` (`capability/fake.rs`) records the `CallContext` of each call so coordinator tests can assert on it.
- `turn/tools.rs` `CallMeta` gains the tool_use id. `turn/mod.rs` threads the `tool_use` id from the dispatch loop into
  `run_one_tool_call`, builds the `CallContext` (turn id, tool_use id, budget from `deps.context_window_tokens` and
  `group_size`, using `turn::context::render_budget_chars`), and applies the truncation marker after `attach_task`.
- `turn/hooks.rs` passes `CallContext { turn_id: Some(ctx.turn_id), .. }`. `gateway/mcp.rs` passes the delegation's turn id.

## 4. Docs

- `docs/capability-author-guide.md`:
  - §2 (request shape) documents `params._meta` and the three keys, and says `_meta` is coordinator-built.
  - The idempotency guidance names `kubeclaw/turn_id` + `kubeclaw/tool_use_id` as the key.
  - §5i (the 1 MiB bullet) documents `kubeclaw/max_response_bytes`, the `kubeclaw/truncated` marker and the model-visible
    line.
- `CHANGELOG.md` `[0.1.0]` Added: one bullet citing #95 and #116.

## 5. Tests

**Unit** (coordinator crate):
- `CallContext` → `_meta`: all keys; omitted keys; empty → `None`.
- Truncation marker: valid → one appended block with the exact text; malformed variants ignored; `isError` true → not
  applied; coexists with a `kubeclaw/task` meta.
- Budget: `min` against `MAX_RESPONSE_BYTES`, divided by group size (group of 1 and of several).

**Integration** (`crates/coordinator/tests/`):
- `capability_mcp.rs` (wiremock): the request body of `tools/call` carries exactly the `_meta` keys given, and no `_meta`
  for an empty context; the over-cap error contains `request less or paginate`.
- A turn-loop test with `FakeCapability`: the recorded context has the turn id, the model's tool_use id and the expected
  budget; a two-call batch has two distinct tool_use ids and a halved budget; a truncated result shows the appended line in
  the stored `tool_result`.
- Hooks: the recorded context has turn id only. Gateway nested `/mcp`: the turn id from the delegation, no tool_use id,
  and a caller-supplied `_meta` is not forwarded.

**e2e**:
- `reference/capability-echo` gains a tool `echo_meta` that returns the request's `params._meta` as JSON text and, when
  its arguments include `{"truncate": N}`, also returns `_meta["kubeclaw/truncated"] = {"omitted_bytes": N}`. Add it to
  the echo capability's tools/list.
- A new e2e test (`e2e/tests/tool_call_meta.rs`) drives a real turn (`CALL_TOOL:echo__echo_meta:{}`) through a
  channel-http adapter (pattern: the echo-capability turn tests) and asserts the reply contains `kubeclaw/turn_id`,
  `kubeclaw/tool_use_id` and a `kubeclaw/max_response_bytes` value no larger than 1048576. A second turn with
  `{"truncate": 123}` asserts the reply contains `[output truncated by the capability: 123 bytes omitted]`.
- A docs gate (`e2e/tests/docs_tool_call_meta.rs`): the guide names all four keys exactly as the coordinator's constants
  spell them, and the CHANGELOG bullet cites #95 and #116.

## 6. Out of scope

Retries by the coordinator (it does not retry `tools/call`); new identity-token claims; per-capability configurable
budgets; `_meta` on `tools/list`.

## 7. Done when

Workspace and e2e gates green (each run reviewed), merged to `v2`, pushed to forgejo, #95 and #116 closed with comments.
