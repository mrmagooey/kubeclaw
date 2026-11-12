# v2 tool-call guard `ask` verdict: per-call user approval (`_meta["kubeclaw/verdict"]: "ask"`)

Status: approved (auto-develop; design coherence review passed in round 2 after round-1 fixes to the declined memory, the
`/mcp` outcome, the prompt framing, rewrite-and-ask and the parallel-segment behaviour). Date 2026-11-12. Base: `v2` @
`c285e70f`. Closes the "per-argument policies" non-goal of `2026-10-22-v2-tool-approval.md` §2 by letting a guard hold the
policy.

## 1. Problem

User approval is static. `approval_tools` (capability manifest), `requires_approval` (registry tool) and an egress profile's
`requires_approval` gate every call of a tool, whatever its arguments. A policy such as "confirm mail to a recipient outside
@example.com" or "confirm a transfer above 500" cannot be expressed: a `kubeclaw.on_tool_call` guard
(`2026-10-30-v2-tool-call-guard.md`) sees the arguments but can only pass, deny or rewrite, and no hook can ask the user
anything.

## 2. Goals and non-goals

Goals:
- A new `on_tool_call` verdict `"ask"`: hold this one call for the approval of the user who started the turn, through the
  existing approval flow (prompt, `/approve <code>`, `/deny <code>`, timeout, audit, fail-closed rules), even when the tool
  is not statically gated.
- An optional reason the user sees in the prompt, and an optional rewrite in the same answer.
- Fail closed wherever no human can answer (scheduled and task-result turns, the workload gateway `/mcp`).
- Audit, reference vehicle, conformance, docs and tests at all three levels.

Non-goals:
- **Human review of output** (a held reply or tool result released by a person). It needs a reviewer queue, persisted
  pending state and a new admin surface; it is a separate change. `ask` is valid on `kubeclaw.on_tool_call` only.
- A manifest flag announcing that a guard asks (see 5, Upgrade).
- Batching several calls into one prompt; approving for anyone but the turn's sender; persisting a pending approval across
  a coordinator restart (unchanged from the approval spec).

## 3. Decisions

| # | Decision |
|---|---|
| D1 | The verdict is the string `"ask"` in `_meta["kubeclaw/verdict"]`. It may carry `_meta["kubeclaw/arguments"]` (an object): **rewrite-and-ask** from one guard. The arguments are validated exactly like a `rewrite` (object, at most 65536 canonical bytes, re-validated against the tool's input schema). |
| D2 | Valid on `kubeclaw.on_tool_call` only. On any other hook `"ask"` is that guard's Failure: `ask is only valid on kubeclaw.on_tool_call`. |
| D3 | Combination: deny > closed Failure > rewrites and asks. Any honoured ask gates the call. A rewrite-and-ask counts as a rewrite for the existing rule that two or more rewrites refuse the call (`tool call refused: guards disagree`). Plain asks never conflict with each other or with one rewrite. A deny or a closed Failure outranks an ask (no prompt, no `call_asked` row). |
| D4 | The prompt names every asking guard, in capability-name order, after the arguments and after the existing `arguments were modified by guard <cap>` line: `approval requested by guard <cap>`, and when the guard gave `_meta["kubeclaw/user_message"]`, `reason given by guard <cap>: "<text>"`. The text passes the existing `sanitize_user_message` (single line, at most 300 characters). The `/approve`, `/deny` and expiry lines always follow unchanged, so guard text cannot stand in for them. |
| D5 | A call that is statically gated **and** asked prompts once, with the guard lines added. |
| D6 | Scheduled and task-result turns: the existing `no_user` refusal. Guards still run first. |
| D7 | Workload gateway `/mcp` (turn and task delegations, where guards run): an ask refuses the call with an `isError` result (HTTP 200, like a guard deny) with the fixed text `tool call refused: guard <cap> requires user approval, which a workload cannot give` (first asking guard by name). Audits: the guard row `call_asked` and an approval row `workload_call`. The static 403 `approval_required` path is unchanged. Rationale: the guard has run and quota is consumed, and the refusal is conditional, so a permanent-looking 403 misleads. |
| D8 | Builtins (`kubeclaw/` tools): a plain ask gates them. A rewrite-and-ask on a builtin is that guard's Failure (builtins cannot be rewritten). |
| D9 | Parallel segments: eligibility stays static (decided before guards). An asked call inside a parallel segment waits at its admission while already-admitted siblings keep running, and later siblings wait for its admission. Cancel and the turn deadline drop the pending prompt exactly as for a static prompt. The guarantee "an approval-gated call never overlaps any other call of its turn" holds for statically gated tools only; a guard-asked call can prompt while earlier siblings execute (and may already have side effects). |
| D10 | Declined memory (the per-turn `repeat_declined` short-circuit): a call gated **only** by asks is remembered under a key of (qualified tool, canonical post-rewrite arguments) — the call the user saw — in a keyspace separate from the per-name key (an enum, not a joined string). A statically gated call keeps today's per-name key, so a decline of a statically gated tool also short-circuits later asked calls of it. |
| D11 | Audit: a new guard reason `call_asked` (verdict `allow`, like `call_rewritten`) for every asking guard whose ask is honoured, on the turn path and on `/mcp`. The human decision is the existing `approval:<tool>` row. A rewrite-and-ask writes `call_rewritten` and `call_asked`. |
| D12 | Upgrade: documented, no manifest flag. An older coordinator reads `"ask"` as an unknown verdict, a Failure: a closed guard (the default) refuses the call, an open guard lets it run ungated. Guides tell authors of asking guards to keep `on_error: "closed"`, because an open guard's own timeout or crash also drops its ask and the call then runs ungated. |
| D13 | Arguments over the approval ceiling (`KUBECLAW_APPROVAL_MAX_ARGS_BYTES`, default 4000) are refused `args_too_large`, as for a static prompt. |

## 4. The interface

### 4.1 Guard answer

```json
{"content": [], "isError": false,
 "_meta": {"kubeclaw/verdict": "ask",
           "kubeclaw/user_message": "the recipient is outside example.com",
           "kubeclaw/arguments": {"to": "bob@other.org", "body": "[redacted]"}}}
```

`user_message` and `arguments` are optional. As for every verdict, a valid `ask` wins over `isError`.

### 4.2 Pipeline (turn path, `admit_tool_call`)

Unchanged order: quota, visibility, re-authorization, schema validation, `on_tool_call` guards, egress gate, approval gate,
dispatch. The approval gate now runs when the tool is statically gated (`approval::gated_with`) **or** at least one ask was
honoured. A background tool is asked once, before its Job starts.

### 4.3 Combination result

`combine_tool_call` returns the verdict (pass, rewritten by one guard, refused) together with the honoured asks
(`asked_by`: capability and optional sanitised reason, in capability-name order). An ask from a guard whose record is an
open Failure is not honoured (that guard contributes nothing).

### 4.4 Prompt

```
Approval needed: the assistant wants to run the tool {tool} with these arguments:
{args}
arguments were modified by guard {rewriter}
approval requested by guard {cap}
reason given by guard {cap}: "{reason}"

To allow it, reply: /approve {code}
To refuse it, reply: /deny {code}
This request expires at {expiry} UTC (in {seconds} seconds).
```

The `modified` line appears only after a rewrite, the `reason` line only when one was given; one `requested`/`reason` pair
per asking guard.

### 4.5 What the model sees

The existing approval refusal texts (`The user declined this tool call.`, expired, no user, too large, not delivered,
repeat). On `/mcp`, the D7 text.

### 4.6 Audit

`authz_audit`: `resource='guard:<cap>'`, `reason='call_asked'`, verdict `allow`, plus the existing approval row. Arguments,
reasons and codes are never written.

## 5. Reference vehicle and conformance

- `reference/capability-echo` `kubeclaw.on_tool_call` triggers: `guard-call-ask` (plain), `guard-call-ask-reason` (with a
  `user_message`), `guard-call-ask-rewrite` (rewrite-and-ask, replacing the arguments as `guard-call-rewrite` does). The
  hook stays `on_error` closed.
- `conformance/capability` C17: an `ask` verdict on the tool-call hook passes (with or without object arguments); on every
  other hook it fails like any invalid verdict.
- `crates/proto/schemas/hook-result.schema.json`: the verdict description lists `ask` (`on_tool_call` only).

## 6. Docs

`docs/capability-author-guide.md` 5f-1 (approval: guard-asked prompts), 5f-2 (the parallel guarantee restated per D9),
5n-3 (verdict table row `"ask"`, combination, prompt lines, the closed recommendation), 5n-4 (`/mcp` outcome);
`docs/tool-author-guide.md` `requires_approval` (a guard can also ask); `docs/INSTALL.md` guard hooks; `CHANGELOG.md`
`[0.1.0]` `### Added` with the upgrade note; the `approval.rs` comment and `2026-11-08-v2-parallel-tool-calls.md` statement
that an approval never overlaps another call. `e2e/gate/affected.map`: `tool_approval` on the `crates/coordinator/src/turn/*`
and `crates/coordinator/src/gateway/*` rules, `guard_hooks` on `conformance/*`.

## 7. Tests

- Unit: `judge` (ask on `on_tool_call`, ask elsewhere = Failure, ask with arguments, ask with arguments on a builtin =
  Failure, reason sanitised); `combine_tool_call` matrix (ask alone, ask + rewrite, rewrite-and-ask + rewrite = disagree,
  ask + deny, ask + closed Failure, ask + open Failure, two asks); the audit reason table; prompt rendering (no reason,
  reason, rewrite + ask, two guards, a reason containing newlines and `/approve XXXXXX` stays one quoted line and the real
  instruction lines stay last); declined-memory keying (ask-only per call, static per name, no collision between an ask-only
  key and a name key for the same tool).
- Integration (`crates/coordinator/tests`): in `tool_call_guard_turn.rs`, an ask on an ungated capability tool prompts and
  approve runs it with the (rewritten) arguments; deny gives the declined text and no dial; decline X then an ask on Y
  prompts; an ask on X again repeats without a prompt; a decline of a statically gated tool short-circuits a later asked call
  of it; ask on a statically gated tool prompts once; scheduled turn -> `no_user`; a builtin ask; a background tool asked
  once before its Job; audit rows. In `mcp_tool_call_guard.rs`, an ask -> the D7 isError text, `call_asked` and
  `workload_call` rows, no dial. In `parallel_tool_calls_turn.rs`, an asked call in a segment prompts while siblings run, and
  cancel while it is pending leaves no pending state.
- e2e: the echo `guard-call-ask` trigger through a real channel, approved and denied; the reason line visible in the prompt.
- Docs pin test `e2e/tests/docs_tool_call_ask.rs` (no cluster, registered in `e2e/gate/no-cluster.txt`).
- Conformance unit tests for C17 `ask`.

## 8. Accepted limits

- An asked call in a parallel segment can prompt while earlier siblings execute (D9).
- An open guard that fails drops its ask (D12).
- On `/mcp` the guard has run and quota is consumed before the ask refuses (D7).
- Human review of output is not delivered (§2).
