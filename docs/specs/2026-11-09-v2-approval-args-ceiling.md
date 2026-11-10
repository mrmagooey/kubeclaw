# Approval argument ceiling (operator-configurable)

**Date:** 2026-11-09. **Base:** `v2` @ `a5cc569a`. **Scenario:** `docs/scenarios.md` #6 (sending an email).
**Amends:** `docs/specs/2026-10-22-v2-tool-approval.md` sections 3 and 4.1 (the fixed 4000-byte ceiling).

## 1. Problem

A tool call that needs approval (`requires_approval` registry tools, capability tools in `approval_tools`) is refused with
reason `args_too_large` when its canonical arguments exceed 4000 bytes (`crates/coordinator/src/turn/approval.rs`
`MAX_ARGS_BYTES`, checked in `turn/mod.rs` at the approval gate). A gated `send_mail` whose body is longer than about 4 KB
can therefore never be approved, whatever the user wants. The ceiling exists because the prompt shows the arguments in full
and the user approves exactly what they read; the value 4000 was a fixed guess, not a property.

## 2. Decisions

| # | Decision | Why |
|---|---|---|
| D1 | The ceiling becomes an operator setting; the prompt is unchanged (compact canonical JSON, in full, never truncated, invisible and bidi controls escaped) | Unblocks long approved calls without weakening "approve what you read"; escaping is what stops a string argument forging prompt lines |
| D2 | Env `KUBECLAW_APPROVAL_MAX_ARGS_BYTES`, parsed like `KUBECLAW_APPROVAL_TIMEOUT_SECONDS` | Deployment-wide policy, beside the sibling approval setting |
| D3 | Default 4000 | Existing deployments see no change; the fix is opt-in for the operator who gates long-bodied tools |
| D4 | Bounds `1000..=32768` bytes | 32768 keeps the whole prompt (arguments plus about 250 bytes of template) well under common outbound message limits (Matrix: 65 536 bytes per event including the envelope) and within what a person will read; 1000 lets an operator tighten it |
| D5 | Refusal reason, model text, typed failure code and audit reason unchanged (`args_too_large`, `This tool call needs approval but its arguments are too large to review.`, `invalid_call`) | Pinned vocabulary; the comparison value is all that changes |
| D6 | A channel that cannot deliver the larger prompt is handled by the existing `prompt_failed` refusal | No new mechanism; documented operator advice instead (section 5) |
| D7 | The ceiling applies to the arguments after any `kubeclaw.on_tool_call` rewrite, as today | No behaviour change; only the comment naming "4 000" is updated |

Not built: a per-tool ceiling (manifest field); attaching over-ceiling arguments as a file; any change to prompt rendering.

## 3. Configuration

`KUBECLAW_APPROVAL_MAX_ARGS_BYTES`: unset means 4000. Otherwise ASCII digits only (no sign, no whitespace, not empty, valid
UTF-8) with a value in `1000..=32768`; anything else aborts coordinator startup with an error naming the variable (the
`parse_bounded_seconds` message shape: `KUBECLAW_APPROVAL_MAX_ARGS_BYTES must be an integer between 1000 and 32768, got
"<raw>"`). The value is in bytes of the canonical arguments (UTF-8 bytes, not characters).

## 4. Behaviour

- `CoordinatorConfig.approval_max_args_bytes: usize` (listed in its `Debug`), carried to the turn loop by
  `TurnControl::with_approval_max_args_bytes(n)` / `TurnControl::approval_max_args_bytes()`, set in
  `TurnControl::from_config`. `TurnControl::default()` and `TurnControl::new` use 4000.
- Approval gate step 3 (tool-approval spec 4.1) becomes: compute the canonical args; if their length in bytes is greater than
  `turn_control.approval_max_args_bytes()`, refuse with reason `args_too_large` (no prompt). A call of exactly the ceiling is
  prompted.
- Constants in `turn/approval.rs`: `DEFAULT_APPROVAL_MAX_ARGS_BYTES = 4000`, `MIN_APPROVAL_MAX_ARGS_BYTES = 1000`,
  `MAX_APPROVAL_MAX_ARGS_BYTES = 32768`; `MAX_ARGS_BYTES` is removed (every use moves to the setting or the default).
- Everything else in the tool-approval spec is unchanged: ordering, refused-set memo, audit rows (arguments never recorded),
  `no_user` for Scheduled and TaskResult turns, `prompt_failed`, typed failure codes.

## 5. Documentation

- `docs/tool-author-guide.md` approval section: the table row reads "arguments over the configured limit (default 4000
  bytes)"; the "Too large" bullet says the limit is the operator's `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` (default 4000, 1000 to
  32768), that it counts canonical UTF-8 bytes, that it must be raised for a gated tool with long arguments (example: an
  email tool whose bodies run to about 10 KB needs about 12000), that a larger limit makes the prompt harder to review in
  full, and that the operator should keep it below what their channels can deliver in one message: an adapter that cannot
  deliver the prompt makes the call `prompt_failed`, and an adapter that silently truncated a long message would defeat
  "approve what you read" (the reference IRC adapter splits long text over several lines; it never truncates).
- `docs/INSTALL.md` coordinator env table: a row for `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` beside
  `KUBECLAW_APPROVAL_TIMEOUT_SECONDS`.
- `docs/specs/2026-10-22-v2-tool-approval.md`: a one-line amendment note at sections 3 and 4.1 pointing here.
- `CHANGELOG.md` `[0.1.0]` (the tag does not exist yet): one entry, stating the default is unchanged and the setting is
  opt-in.
- `docs/PROJECT-STATE.md`: built, accepted limits (one deployment-wide value; a long prompt is one message the user must
  scroll; channel delivery limits are the operator's to match), follow-ups not built (per-tool ceiling; over-ceiling
  arguments as an attached file).
- `e2e/tests/docs_tool_approval.rs`: the `4000 bytes` pin becomes pins on the new wording and the variable name;
  a new docs pin for the INSTALL row and the CHANGELOG entry.

## 6. Tests

- **Unit** (`config.rs`): `parse_approval_max_args_bytes` — unset 4000; 1000 and 32768 accepted; `999`, `32769`, `-1`,
  ` 5`, empty, `4k`, `+4000` and non-UTF-8 refused naming the variable; `from_env` carries the value and a bad value aborts.
  (`turn/control.rs` or `approval.rs`): `TurnControl` default 4000 and the setter round-trips. `approval.rs`: the existing
  boundary test uses `DEFAULT_APPROVAL_MAX_ARGS_BYTES`.
- **Integration** (`crates/coordinator/tests/tool_approval_turn.rs`): the existing `oversized_args_refused_without_a_prompt`
  still holds at the default (4000 prompted, 4001 refused). New: with `with_approval_max_args_bytes(8000)` a call of exactly
  8000 canonical bytes is prompted, approved and dispatched, receiving exactly the approved arguments; a call of 8001 is
  refused `args_too_large` with no prompt, audit reason `args_too_large`, typed failure `invalid_call`; a 6000-byte call
  under the default ceiling is still refused (the setting, not the call, decides). `tool_call_guard_turn.rs` comment updated.
- **e2e** (`e2e/tests/tool_approval.rs`, real cluster and `reference/channel-http`): the e2e coordinator runs with
  `KUBECLAW_APPROVAL_MAX_ARGS_BYTES=8000` (added to the existing coordinator env patch in `e2e/manifests/kustomization.yaml`,
  and set on the running cluster with `kubectl set env`). Through the capability path (echo's `echo` tool in
  `approval_tools`): a call whose canonical arguments are about 6000 bytes produces a prompt containing the full arguments,
  `/approve` runs it and the reply carries the echoed text; a call of about 9000 bytes produces no prompt, the tool result is
  the too-large text and an `args_too_large` audit row is written. The default-4000 boundary at runtime is covered at the
  integration level only (the e2e cluster deliberately runs a raised value).
