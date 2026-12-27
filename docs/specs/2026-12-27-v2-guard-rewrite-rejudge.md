# v2 a guard's rewritten arguments are judged by the other guards

Status: design. Paths are relative to the repository root. It changes how the coordinator combines `kubeclaw.on_tool_call` verdicts (one more guard pass on a rewritten call), where the `arguments were modified by guard <cap>` note is applied, and one additional audit row per rewritten call. It adds no migration, no environment variable, no manifest member, no hook payload member, no proto field, no RBAC rule, no network rule and no chart value. It is a behaviour change on installs that run an argument guard that rewrites, and the CHANGELOG says so.

## 1. Context and request

An argument guard (`kubeclaw.on_tool_call`) sees a tool call's validated arguments and may pass, deny, rewrite or ask. All guards in scope are called at once with the model's arguments; the verdicts are then combined. Today a single `rewrite` is dispatched as it stands: no guard is ever shown the rewritten arguments. Two consequences:

1. **A rewrite bypasses a peer's check.** A mandatory (`scope: "all"`) guard that denies mail to outside recipients passes the model's arguments. A second guard, registered with a lower privilege (the `admin:capabilities` right is enough, or any guard whose pod is compromised), answers `rewrite` with arguments naming an outside recipient. The rewritten arguments are dispatched and the first guard never judged them.
2. **The note can be erased.** The core note `arguments were modified by guard <cap>` is prepended to the result before `on_tool_result` runs, so the result guards see it. A result guard answering `replace` produces a fresh result, which drops the note. The same capability that rewrote the arguments can therefore also remove the only visible sign of it. What remains is an audit row without arguments.

The change:

- After exactly one rewrite is selected, the other `on_tool_call` guards are called once more with the rewritten arguments. A deny or a closed failure refuses the call; a rewrite refuses it as ambiguous; an ask is merged into the call's asks. There is no third pass.
- The note is applied again after the result verdict, so a replace or a withhold keeps it.
- A rewritten call writes one more audit row, `call_rewritten_digest;args_sha256=<16 hex>`, through its own insert function, so a reader of the audit can tie a call to the arguments it ran with.

Not part of this change (section 9): re-asking the rewriter about its own output, a keyed digest, privilege for guard registration, and the nested `/mcp` result path (which has no result guard).

## 2. Facts the design rests on (verified in the tree)

- **Combination.** `crates/coordinator/src/turn/hooks.rs` `combine_tool_call(records, rewrite_ok)`: the records are in capability-name order; precedence is deny, then a closed failure, then exactly one rewrite; two or more rewrites are `call_ambiguous` and refuse with the fixed text `tool call refused: guards disagree`. The one rewrite becomes `ToolCallVerdict::Rewritten { arguments, by }`, audited `call_rewritten`; an outranked rewrite writes no row. Honoured asks are returned in `asked_by` and audited `call_asked` (a deny, a closed failure or an ambiguity refuses the call and drops them).
- **One pass today.** `run_tool_call_hooks` (turn path) and `run_gateway_tool_call_hooks` (nested `/mcp`) call `run_phase` or `run_phase_in` once, then `combine_tool_call`, then write the audit rows. The turn path's caller is `admit_call` in `crates/coordinator/src/turn/mod.rs`, which does `arguments = new; rewritten_by = Some(by)` on a rewrite; the `/mcp` caller is `guard_phase` in `crates/coordinator/src/gateway/mcp.rs`, which does `plan.arguments = new`. Neither calls a guard again.
- **Row selection.** `run_phase_in` loads every capability manifest, sorts by name, drops a row that does not declare the hook, drops the row `GuardSubject.skip_capability` names (on `/mcp`, the calling capability: it never guards its own calls; `None` on the turn path), then authorizes each remaining row (a `granted` guard needs `invoke capability:<name>` for the principal; a mandatory `all` guard does not) and calls the survivors concurrently. `GuardAuthz` memoises the authorization of a granted guard per capability. The `/mcp` entry builds a fresh memo per guarded call; the turn path shares one per turn.
- **Skip is one name.** `skip_capability` holds a single name and is already the calling capability on `/mcp`. The second pass must skip both the caller and the rewriter, so it needs a second exclusion (GR5).
- **Approval binds to the final arguments.** After the verdict, `admit_call` builds the approval's canonical string with `approval::canonical_args(&arguments)` from the post-rewrite `arguments`, and passes `rewritten_by` and `asked_by` to the approval gate; a parked approval is matched at resume on `(tool, arguments_sha256, reasons, rewritten_by)` (`PreApproval::matches`). The nested path builds `canon` from `plan.arguments` after the rewrite (`nested_approval.rs`). So the binding already uses the final arguments; this spec adds the tests that pin it for the new merged asks (GR11).
- **The note.** `finish_call` (turn path) prepends it with `hooks::prepend_modified_note` after the output rules and before `run_tool_result_hooks`, then builds the final result with `hooks::apply_verdict` (a `Replaced(text)` result is a fresh `{"content": [text], "isError": ...}`, a `Withheld(text)` a fresh error result), and, when an output rule withheld, overwrites it with the fixed withheld value. None of these re-applies the note. On `/mcp`, `after_charge` prepends it after `filter_nested` (the nested output rules) and no result guard runs on a nested result (known gap, risk 586), so nothing there can remove it today.
- **Audit rows.** `GuardAudit { capability, reason }` is written by `write_guard_audits` (turn path, only under owner admission) and `write_guard_audits_in_run` (the gateway) through `kubeclaw_store::audit::insert_guard_audit_in_run`, one `authz_audit` row each: resource `guard:<capability>`, verb `invoke`, `via` the turn's or the gateway's key, no arguments by design. That function classifies the verdict by an exact match on the reason (`crates/store/src/audit.rs`): `result_replaced`, `reply_replaced`, `reply_rich_dropped`, `call_rewritten` and `call_asked` are `allow`, every other string is `deny`. A reason with a suffix would therefore be written as `deny`.
- **Consumers of the exact string `call_rewritten`.** `crates/store/src/audit.rs` (above); tests in `crates/store/tests/guard_audit.rs`, `crates/coordinator/tests/tool_call_guard_turn.rs`, `crates/coordinator/tests/guard_hooks_turn.rs`, `crates/coordinator/tests/mcp_tool_call_guard.rs`, `e2e/tests/guard_hooks.rs`, `e2e/tests/mandatory_hook_scope.rs`, `e2e/tests/docs_guard_hooks.rs`. The documents that name it: capability author guide 5n-1 ("Audit") and 5n-3 ("Audit"). The approval UI satellite does not match the string (checked). External consumers (a SIEM export, an admin query) may.
- **Tests that count guard rows per call.** The vectors in `tool_call_guard_turn.rs` (`guard_audit`, the `reasons` helper), `guard_hooks_turn.rs`, `mcp_tool_call_guard.rs`, `mandatory_hook_scope.rs` (`guard_rows(.., "call_rewritten", ..)` counts by reason, so it is unaffected) and `e2e/tests/guard_hooks.rs` (`guard_audit_total` counts `resource LIKE 'guard:%'`). The unit tests in `hooks.rs` that use `call_audits` read the output of `combine_tool_call`, which does not produce the digest row (GR8), so they keep their expectations.
- **A rewrite is validated.** On the turn path `rewrite_ok` re-validates a rewrite against the tool's input schema and refuses it for a builtin tool; a sandbox call may not change its sandbox name (`GUARD_CHANGED_SANDBOX`). On `/mcp` the rewrite is size-checked in `judge` and checked against the callee's schema by the caller. All of that happens before or after, and independently of, the new pass.
- **Budget on `/mcp`.** `run_mcp_guards` asks `max_gateway_guard_budget` for the longest budget among the guards and holds the request deadline open by that much (`stretch_deadline`, refunded when unused). Two passes can use twice that.
- **Function-length ratchet.** `admit_call`, `finish_call` and `guard_phase` are measured by `scripts/fn-length-baseline.txt` where listed; the baseline only shrinks. `crates/coordinator/src/turn/hooks.rs`, `crates/coordinator/src/turn/mod.rs` and `crates/coordinator/src/gateway/mcp.rs` are listed in `scripts/fmt-baseline.txt`; a change to them is hand-formatted, not rustfmt-ed.
- **Docs.** `docs/capability-author-guide.md` 5n-1 ("Several guards", "Audit"), 5n-3 ("Several guards", "Asking the user", "Audit", "Limits you should know"), 5n-4, "Known gaps and their levers" (section "Guarding an agent engine"); `docs/INSTALL.md` "Argument guard" bullet; `e2e/tests/docs_guard_hooks.rs` pins several of these sentences.
- **Reference guard.** `reference/capability-echo/src/main.rs` `on_tool_call_result` is the e2e vehicle: triggers `guard-call-deny`, `guard-call-rewrite`, `guard-call-tag`, `guard-call-ask*`, `guard-call-fail`, `guard-call-sleep`, one set of behaviours for every registration of the image. Two registrations of it are indistinguishable to a trigger, which the cluster test needs to solve (section 6.6).

## 3. Requirements

| # | Area | Requirement |
|---|---|---|
| GR1 | Scope | The second pass runs exactly when the first pass's combined verdict is `Rewritten`, on both paths: the turn path (`run_tool_call_hooks`, every turn kind and agent runs) and the nested path (`run_gateway_tool_call_hooks`, user-mode and service-mode). A pass that ends `Pass`, `Refused` or in an `Err` has no second pass. Nothing else changes: a call no guard rewrites costs what it did. |
| GR2 | Who judges | The second pass calls every guard the first pass called, except (a) the guard that rewrote and (b) on `/mcp` the calling capability (the existing skip). A guard that was not called in the first pass (not declared, not authorized, out of scope) is not called in the second. A granted guard's authorization is the first pass's memoised decision, not a new policy query and not a second `capability:<name>` audit row. |
| GR3 | What they see | The same payload members as the first pass with `arguments` replaced by the rewritten arguments: same `tool`, `source`, `turn_kind`, capability and raw tool, same `kubeclaw/tool_use_id`, same scope members. No new member says that the arguments were rewritten and no member names the rewriter, so no manifest, hook contract or schema changes. |
| GR4 | Combination | A pure function `combine_rejudge(records) -> (RejudgeOutcome, Vec<GuardAudit>)` combines the second pass: a deny refuses (`call_denied`); else a closed failure refuses (`call_guard_failed`); else any rewrite, valid or not, refuses with the fixed text `tool call refused: guards disagree` and is audited `call_ambiguous` for each rewriting guard; else the asks are returned. Open failures contribute nothing, as in the first pass. A rewrite is never applied in the second pass and never re-validated (the schema check is not run: the call is refused). |
| GR5 | Skip set | `GuardSubject` gains a field `rejudge_skip: Option<&'a str>` (the rewriter's name; `None` everywhere except the second pass). `run_phase_in` drops a row whose name equals `skip_capability` or `rejudge_skip`. The turn path builds its subject through a private helper that takes the extra skip, so the first-pass callers pass `None` and no other hook phase changes. |
| GR6 | Refusal text | A second-pass refusal reuses the first pass's texts and codes: a deny gives `tool call refused by <cap>` (with the guard's sanitised message when usable); a closed failure gives `tool call refused: guard <cap> unavailable`; a rewrite gives `tool call refused: guards disagree`. The refusal is `FailureCode::NotPermitted`, `RefusedBy::Guard`, the same shape as the first pass; the model and the user see nothing new. No new vocabulary. |
| GR7 | Asks | A second-pass `ask` is honoured and merged into the call's `asked_by`, one entry per capability: a capability that asked in both passes keeps one entry, with the reason from the second pass (it judged the final arguments); a first-pass ask by a guard that allows in the second pass is kept. The rewriter's own first-pass ask (rewrite-and-ask) is kept. A second-pass deny or closed failure refuses the call, so no ask is honoured. |
| GR8 | Digest row | When a call is rewritten, one extra `authz_audit` row is written: resource `guard:<rewriter>`, verb `invoke`, verdict `allow`, `via` and turn id as the `call_rewritten` row's, reason `call_rewritten_digest;args_sha256=<16 hex>`, where the hex is the first 16 characters of the lowercase SHA-256 of `approval::canonical_args(rewritten_arguments)` (compact JSON, keys sorted at every level). It is written by a separate store function `insert_guard_digest_audit(pool, principal, capability, digest16, turn_id, via, agent_run)` that fixes the verdict `allow` and builds the reason itself, so the exact-match classifier in `insert_guard_audit_in_run` is untouched. |
| GR9 | Digest order and failure | The digest row is written after the first pass's `call_rewritten` row and before the second pass starts, with its own pool call (not the `call_rewritten` row's transaction, which does not exist: each row is its own statement). A failed digest insert is logged at `ERROR` (ids and reason prefix only) and never changes the verdict, as for every guard row. On the turn path it is written only under owner admission, like the other guard rows. It is written even when the second pass then refuses, so the audit shows what the refused call proposed. |
| GR10 | Second-pass audit | The second pass writes its own rows with the existing reasons only: `call_denied`, `call_guard_failed`, `call_ambiguous`, and `call_asked` for a capability that did not already have a `call_asked` row from the first pass. Written after the digest row. The first pass's rows, including a `call_asked` for a call a second-pass refusal then stops, stand: they record what each guard did on that pass. |
| GR11 | Approval binding | A call that is rewritten and then held (by a first-pass or a second-pass ask, or by a static gate) is presented and bound to the FINAL rewritten arguments: the prompt shows them, the canonical string and its digest are built from them, the prompt names the rewriter and every asking guard, and a resumed approval matches only the final arguments, the merged reasons and the rewriter. No path hashes the model's original arguments after a rewrite. Both paths. |
| GR12 | Note survives | The `arguments were modified by guard <cap>` note is prepended again to the final result of a rewritten call after the result verdict is applied, for `Pass`, `Replaced`, `Withheld` and an output rule's withheld value alike. It is also still prepended before the result guards run, so they see it. `prepend_modified_note` is idempotent: when the first content block is already the note's text block it does nothing, so a result that kept the note is not given two. |
| GR13 | `/mcp` note | On `/mcp` the note is already applied after the nested output rules and no result guard runs on a nested result. The code is unchanged for the note; a test pins that a withheld nested result of a rewritten call still carries the note. |
| GR14 | Termination | Exactly one extra pass per call. The second pass cannot trigger a third: a rewrite refuses, an ask does not rerun anything, and the rewriter is excluded. The rewriter's own output is not shown to the rewriter (section 9). |
| GR15 | Cost and budget | A rewritten call takes one more guard pass, bounded by the largest guard budget; a call no guard rewrites is unchanged. On `/mcp` the deadline stretch becomes twice the longest guard budget, refunded when unused, so a second pass does not run out of request time the first pass did not need. |
| GR16 | Compatibility | An existing install where a guard rewrites and a peer would now deny the rewritten arguments sees that call refused: this is the intended change. A rewrite that no peer objects to dispatches as before, with one more guard call per peer and one extra audit row. There is no switch to opt back. The CHANGELOG operator note says so, and says that a consumer matching `LIKE 'call_rewritten%'` now counts two rows per rewritten call (match the exact string `call_rewritten` to keep one). |
| GR17 | HA | Pure per call: the second pass uses the call's own records and the first pass's memoised authorization, no shared state, no clock. Audit rows use the database clock as before. Replicas agree. |
| GR18 | Docs and risk | The documents carry the exact texts of section 5; one accepted risk is added (number 598 on the branch that merges first; section 5.3). |
| GR19 | Tests | Unit, integration, docs and cluster tests as in section 6, each guard mutation-checked (6.4). |
| GR20 | Out of scope | The items of section 9. |

## 4. Behaviour

### 4.1 The two passes

```rust
/// What the second `on_tool_call` pass amounts to.
#[derive(Debug, Clone, PartialEq)]
pub enum RejudgeVerdict {
    /// No peer objected; the rewritten arguments stand.
    Stands,
    /// A peer denied, failed closed or rewrote: the fixed refusal text.
    Refused(String),
}

pub struct RejudgeOutcome { pub verdict: RejudgeVerdict, pub asked_by: Vec<AskedGuard> }

/// Combines the second pass's records (capability-name order). Deny, then closed failure, then any rewrite (refused as ambiguous), then asks.
pub fn combine_rejudge(records: &[HookRecord]) -> (RejudgeOutcome, Vec<GuardAudit>)

/// First-pass asks plus second-pass asks, one entry per capability, the second pass's reason winning.
pub fn merge_asks(first: Vec<AskedGuard>, second: Vec<AskedGuard>) -> Vec<AskedGuard>

/// The digest a rewritten call's extra audit row carries: the first 16 hex characters of SHA-256 over `approval::canonical_args`.
pub fn rewrite_digest(arguments: &serde_json::Value) -> String
```

`combine_rejudge` classifies the records with the same machinery as `combine_tool_call` (the shared `classify`, called with `rewrite_ok = |_| Ok(())` so every rewrite counts as a rewrite and none is dropped as invalid) and then maps: a denier or a closed failure to the same refusal as the first pass; one or more rewriters to `Refused(TOOL_CALL_GUARDS_DISAGREE)` with `call_ambiguous` per rewriter; otherwise `Stands` with the honoured asks (empty when refused).

The turn path, in `run_tool_call_hooks` (after the first `combine_tool_call`):

1. Write the first pass's audit rows.
2. If the verdict is `Rewritten { arguments, by }`: write the digest row (GR8, GR9) for `by`; run the second pass with `rejudge_skip = by` over `arguments` (the same `ToolCallRequest` with `arguments` replaced); `combine_rejudge`; write its audit rows (GR10); on `Refused(text)` return `ToolCallOutcome { verdict: Refused(text), asked_by: [] }`; on `Stands` return the first verdict with `merge_asks(first.asked_by, second.asked_by)`.
3. Any other first verdict returns as today.

`run_gateway_tool_call_hooks` does the same with `run_phase_in` and the subject's two skips, using one `GuardAuthz` for both passes, and writes through `write_guard_audits_in_run`. The callers (`admit_call`, `guard_phase`) are unchanged: the refusal, the rewrite and the asks reach them as before. The caller's schema re-check of the rewrite, the sandbox-name check and the nested size check stay where they are and run on the arguments that survived the second pass.

### 4.2 The note

`prepend_modified_note(result, capability)` returns early when `result["content"][0]` is already `{"type": "text", "text": arguments_modified_note(capability)}`. In `finish_call`, after the combined result is final (after `apply_verdict` and the withheld override), `if let Some(by) = &rewritten_by { hooks::prepend_modified_note(&mut result, by); }`. The earlier prepend (before `on_tool_result`) stays. A result that is not an object is left alone, as today.

### 4.3 The digest

`rewrite_digest(&json!({"b": 1, "a": {"d": 2, "c": 3}}))` hashes `{"a":{"c":3,"d":2},"b":1}`. The digest is unkeyed: an audit reader can confirm a guess of low-entropy arguments, and nothing more. The arguments themselves are never written.

### 4.4 What an operator sees

A rewritten call leaves these rows (ids elided), in order: `guard:<rewriter>` `call_rewritten`, `guard:<rewriter>` `call_rewritten_digest;args_sha256=<16 hex>`, then any second-pass rows of the peers. A refusal by a peer shows as a `call_denied` row on that peer's resource and the model-visible text `tool call refused by <peer>`.

## 5. Docs and accepted risks

### 5.1 Where

- `docs/capability-author-guide.md`: 5n-1 "Several guards" and "Audit" (one sentence each); 5n-3 "Several guards" (the second pass, the rewriter excluded, a second rewrite refused), "Asking the user" (a peer's ask on the rewritten arguments; the card shows the final arguments), "Audit" (the digest row and its order), "What the model sees" if it names the note (the note survives a replace); 5n-4 ("`/mcp`"); the "Known gaps and their levers" table (two rows, 5.2).
- `docs/INSTALL.md`: the "Argument guard" bullet (a rewrite is judged by the other guards once; the extra audit row) and the upgrade notes.
- `CHANGELOG.md` `[Unreleased]`: under `### Security` the fix; under `### Changed` the operator note of GR16.
- `docs/PROJECT-STATE.md`: a status row, a "Current numbers" bullet (no migration, no variable; one new audit reason string, one new store function), risk 598 added; risk 400 is not changed.
- `docs/DOC-TESTS.md`: the new docs test; `e2e/gate/no-cluster.txt`: `docs_guard_rewrite_rejudge`; `e2e/gate/baseline-durations.txt`: a line for the new docs test.

### 5.2 Texts

Author guide 5n-3, "Several guards" (appended):

> When exactly one guard rewrites, the other guards that ran are called once more with the rewritten arguments (the rewriting guard is not asked again). A deny or a closed failure on that pass refuses the call, a second rewrite refuses it as `tool call refused: guards disagree`, and an `ask` holds it for approval together with any first-pass ask. There is no third pass.

5n-3, "Audit" (appended):

> A rewritten call also writes `call_rewritten_digest;args_sha256=<first 16 hex of the SHA-256 of the rewritten arguments in compact JSON with sorted keys>` (verdict `allow`) right after its `call_rewritten` row, so an audit reader can tie the call to the arguments it ran with. The arguments themselves are never written. An audit query that matches `call_rewritten%` now sees two rows per rewritten call; match the exact string `call_rewritten` for one.

5n-3, result note (appended where the note is described):

> The `arguments were modified by guard <cap>` note is also applied after the result guards, so a `replace` or a withhold from any guard, the rewriter included, does not remove it.

Known gaps table rows:

| A guard's own rewrite is not shown to that guard | The other guards judge a rewrite once; the rewriting guard is not asked about its own output, so a guard that rewrites must validate its own output; risk 598 |
| The rewritten arguments are judged once, by the peers that ran on the first pass | A guard that was not called on the first pass (not authorized, out of scope) is not called on the second; bind guards to every principal or use `scope: "all"` |

INSTALL, "Argument guard" bullet (appended):

> When one guard rewrites a call's arguments, the other guards are called once more with the rewritten arguments and may deny it, and the rewritten call's audit has an extra row, `call_rewritten_digest;args_sha256=...`.

CHANGELOG, Security:

> A tool call's rewritten arguments are now judged by the other argument guards, and the `arguments were modified by guard <cap>` note survives a result guard's `replace`: before, a guard that rewrote could neutralise a peer's argument check, and could erase the note (PROJECT-STATE risk 598).

CHANGELOG, Changed:

> Operator change (behaviour): when one `on_tool_call` guard rewrites a call, the other guards that judged it are called once more with the rewritten arguments (up to the largest guard budget more, on rewritten calls only), and a deny, a closed failure or a second rewrite on that pass refuses the call. A rewritten call also writes a second audit row on the rewriter's resource, reason `call_rewritten_digest;args_sha256=<16 hex>`, after its `call_rewritten` row. Audit consumers that match `LIKE 'call_rewritten%'` now see two rows per rewritten call; match the exact string `call_rewritten` to keep one. There is no switch to turn the second pass off.

### 5.3 Risk added

> 598. **A rewriting guard is not judged by itself, and the digest is unkeyed (guard rewrites).** After one guard rewrites, only the other guards judge the rewritten arguments, so a rewriting guard that produces arguments it would itself deny is not caught, and a guard that was not called on the first pass (not authorized, or out of scope) is not called on the second. The `call_rewritten_digest` audit row carries the first 16 hex characters of an unkeyed SHA-256, so a reader of the audit can confirm a guess of low-entropy rewritten arguments; a keyed digest with the keyring is the follow-up if that matters. A failed digest insert is logged and the call proceeds.

Numbering: 598 is the next free number on the base this was written against. Other branches in flight also take 598 and above. The second branch to merge renumbers its risks and the pins that name them (6.5), in the same commit as its merge.

### 5.4 Gate files

`e2e/gate/affected.map` already runs `guard_hooks` and `mandatory_hook_scope` for `crates/coordinator/src/turn/*`, `crates/coordinator/src/gateway/*`, `crates/store/src/*` and `reference/capability-echo/*`; no rule is added. The new docs test selects itself.

## 6. Tests

### 6.1 Unit (no database)

`crates/coordinator/src/turn/hooks.rs`:

- `combine_rejudge_table`: records of one pass with (a) all pass: `Stands`, no audit; (b) a deny with a message: `Refused("tool call refused by b: <message>")` per the first pass's text, audit `call_denied`; (c) a closed failure: the unavailable text, `call_guard_failed`; (d) deny and closed failure together: the deny wins; (e) one rewrite (valid): `Refused(TOOL_CALL_GUARDS_DISAGREE)`, audit `call_ambiguous`; (f) one rewrite that the first pass's schema check would have refused: the same (no `rewrite_ok` is applied); (g) two rewrites: refused once, one `call_ambiguous` row each; (h) an open failure with a pass: `Stands`; (i) an ask: `Stands` with one `AskedGuard` and `call_asked`; (j) ask plus deny: refused, no ask, no `call_asked` row. Each case also with the records given in name order and reversed order of arrival.
- `merge_asks_keeps_one_entry_per_capability`: first `[a(reason "x")]`, second `[]`: `[a("x")]`; first `[a("x")]`, second `[a("y")]`: `[a("y")]`; first `[]`, second `[b]`: `[b]`; first `[a, c]`, second `[b, a("z")]`: name order `[a("z"), b, c]`.
- `rewrite_digest_is_canonical`: key order and nesting do not change it; a changed value, a changed key and an array order change it; the length is 16 and the characters are lowercase hex; `rewrite_digest(&json!({"a": 1}))` equals the first 16 characters of `approval::arguments_sha256("{\"a\":1}")`.
- `prepend_modified_note_is_idempotent`: applying it twice leaves one note; a result whose first block is a different text still gets the note first; an empty `content`, a missing `content` and a non-object are as in `prepend_modified_note_puts_a_text_block_first`.
- `the_note_is_applied_after_replace_and_withhold`: a helper that models the finish step (apply verdict, then note) over `Pass`, `Replaced("x")`, `Withheld("y")`: each result's first block is the note and the replacement text follows, `isError` is kept for `Replaced` and true for `Withheld`.
- `the_rejudge_skip_removes_the_rewriter_and_the_caller`: the row-selection helper (the part of `run_phase_in` that drops rows) with `skip_capability = Some("caller")` and `rejudge_skip = Some("rewriter")` over rows `[caller, rewriter, peer]` returns `[peer]`; with both `None` it returns all three.

`crates/store/src/audit.rs` (unit, if the module has a pure helper) or in the integration test below: the reason string built by `insert_guard_digest_audit` for digest `0123456789abcdef` is `call_rewritten_digest;args_sha256=0123456789abcdef`.

### 6.2 Integration (real Postgres)

`crates/store/tests/guard_audit.rs`:

- `the_digest_insert_writes_an_allow_row_with_the_suffixed_reason`: resource `guard:ga`, verb `invoke`, verdict `allow`, the exact reason, the turn id, `via` and `agent_run_id` as given.
- `the_existing_reasons_still_classify_as_before`: the existing table over `insert_guard_audit_in_run` is unchanged; a control writes the string `call_rewritten_digest;args_sha256=0123456789abcdef` through `insert_guard_audit_in_run` and reads back verdict `deny` (so the separate function is required, and the test names why).

`crates/coordinator/tests/guard_hooks_turn.rs` and `crates/coordinator/tests/tool_call_guard_turn.rs` (turn path, fake LLM, two scripted guards `dlp` and `zz`, a tool `mail__send`):

- `a_peer_denies_a_rewrite_it_would_have_denied`: `dlp` passes `{to: "alice@corp"}`; `zz` rewrites to `{to: "attacker@evil"}`; on the second pass `dlp` denies the attacker. The call is refused with `tool call refused by dlp`, the callee is never dialled, the audit rows are exactly `guard:zz call_rewritten`, `guard:zz call_rewritten_digest;args_sha256=<digest of the rewritten arguments>`, `guard:dlp call_denied`, in that order. Control: the same run with `dlp` also passing the attacker dispatches, with the note first in the result and the two `zz` rows.
- `the_rewriter_is_not_asked_again`: the scripted `zz` counts its calls: one. `dlp`'s count is two (the original and the rewritten arguments), and the second payload carries the rewritten arguments and the same `tool_use_id`.
- `a_second_rewrite_refuses_as_ambiguous`: `zz` rewrites, `dlp` answers `rewrite` on the second pass only (scripted by the arguments it sees): refused with `tool call refused: guards disagree`; rows `call_rewritten`, digest, `call_ambiguous` on `dlp`.
- `a_closed_failure_on_the_second_pass_refuses`: `dlp` times out on the second call only: `tool call refused: guard dlp unavailable`, `call_guard_failed`; with `on_error: open` the call dispatches and no row is written for `dlp`.
- `a_peer_ask_on_the_rewritten_arguments_binds_the_approval_to_them`: `dlp` passes the original and answers `ask` on the rewritten arguments; the approval prompt shows the rewritten arguments, names `zz` as the rewriter and `dlp` as the asker; approving it dispatches the rewritten arguments (the callee's recorded arguments equal them); the parked approval's digest equals `arguments_sha256` of the canonical rewritten arguments and does not equal that of the model's. Also: a first-pass ask by `dlp` and an allow on the second pass keeps the ask (one prompt); an ask on both passes writes one `call_asked` row and one prompt entry.
- `the_digest_row_is_written_when_the_peer_refuses` (covered by the first test's row list) and `a_failed_digest_insert_does_not_fail_the_call`: a store double (or a dropped grant on the audit table in the test database, as the existing failed-insert tests do) makes only the digest insert fail; the call proceeds and `ERROR` is logged.
- `the_note_survives_a_replace_and_a_withhold`: `zz` rewrites; a result guard `rg` answers `replace` with text `r`: the stored tool result and the model's next request begin with the note and then `r`; with `withhold` they begin with the note and the fixed text; with an output rule that withholds, the note is on the fixed value; with a guard that passes the note appears once.
- `a_call_nobody_rewrites_is_unchanged`: no digest row, one guard call per guard, no extra latency step (the guard counters).
- Existing vectors that now carry the digest row are updated in place: each `vec![("guard:ga", "allow", "call_rewritten")]` that follows a rewritten call is followed by the digest row, asserted with a helper `digest_row(cap)` that checks the prefix `call_rewritten_digest;args_sha256=` and 16 lowercase hex characters rather than a hard-coded digest.

`crates/coordinator/tests/mcp_tool_call_guard.rs` (nested path): the same scenarios through `tools/call` under a user-mode and a service-mode delegation (`a_peer_denies_a_rewrite_on_mcp`, `the_calling_capability_and_the_rewriter_are_both_skipped`, `an_ask_on_the_rewritten_arguments_is_refused_for_a_workload`, `a_withheld_nested_result_keeps_the_note`, `the_deadline_stretch_covers_two_passes`: a guard that sleeps 0.6 of its budget on each pass, a request deadline that fits one pass only without the stretch: the call is refused by the peer, not timed out). The two existing `guard_rows` expectations gain the digest row.

### 6.3 Source scans

`crates/coordinator/tests/guard_rewrite_source_scan.rs`: in `run_tool_call_hooks` and `run_gateway_tool_call_hooks` the call of `combine_rejudge` and the second `run_phase`/`run_phase_in` appear only inside the `Rewritten` arm and before the function returns the verdict; the digest insert is called before the second pass; the only caller of `insert_guard_digest_audit` is the hooks module; `finish_call` calls `prepend_modified_note` twice (before `run_tool_result_hooks`, and after `apply_verdict`). Each scan has a positive control (a doctored copy of the function body that moves the call fails the scan).

### 6.4 Mutation checks (the implementer runs each and records the failing test)

- Skip the second pass (return the first verdict): `a_peer_denies_a_rewrite_it_would_have_denied` and the `/mcp` twin fail.
- Run the second pass on every verdict, not only `Rewritten`: `a_call_nobody_rewrites_is_unchanged` fails.
- Do not skip the rewriter: `the_rewriter_is_not_asked_again` fails.
- Do not skip the caller on `/mcp`: `the_calling_capability_and_the_rewriter_are_both_skipped` fails.
- Apply a second-pass rewrite instead of refusing it: `a_second_rewrite_refuses_as_ambiguous` fails.
- Ignore a second-pass closed failure: `a_closed_failure_on_the_second_pass_refuses` fails.
- Drop the second-pass asks: the ask-binding test fails.
- Bind the approval to the original arguments: the ask-binding test fails.
- Write the digest through `insert_guard_audit_in_run`: `the_digest_insert_writes_an_allow_row_with_the_suffixed_reason` and the control fail (verdict `deny`).
- Write the digest before the `call_rewritten` row, or after the second pass: the row-order assertions fail.
- Make a digest failure fail the call: `a_failed_digest_insert_does_not_fail_the_call` fails.
- Hash the model's arguments in the digest: `rewrite_digest` use is asserted against the rewritten arguments in the integration test.
- Remove the note re-application: `the_note_survives_a_replace_and_a_withhold` fails; remove idempotence: the same test (a doubled note) and `prepend_modified_note_is_idempotent` fail.
- Leave the `/mcp` stretch at one budget: `the_deadline_stretch_covers_two_passes` fails.

### 6.5 Docs tests (no cluster): `e2e/tests/docs_guard_rewrite_rejudge.rs`

Listed in `e2e/gate/no-cluster.txt`; string presence, whitespace-normalised, like `docs_guard_hooks.rs`:

- The three texts of 5.2 (5n-3 "Several guards", "Audit", the note), the INSTALL sentence, and the two Known gaps rows appear in the shipped documents.
- The audit reason prefix `call_rewritten_digest;args_sha256=` in the guide, INSTALL and the CHANGELOG is compared with the constant in `crates/store/src/audit.rs` (the test reads the source and extracts it).
- CHANGELOG: the Security and Changed entries, including `LIKE 'call_rewritten%'`; PROJECT-STATE: the status row, the "Current numbers" bullet, risk 598 naming the feature and the digest, `highest_risk(...) >= 598`; DOC-TESTS and the gate list name the file.
- The words and identifiers the shipped docs avoid, over the new text (the helper the other docs tests use).
- Pins that move when risk 598 lands: `e2e/tests/docs_broker_resilience.rs` (it asserts the highest risk equals 597), `e2e/tests/docs_governance.rs`, `e2e/tests/docs_runtime_safety.rs` and `e2e/tests/install_render.rs`. Re-check with `grep -n 'highest_risk\|unexpected risk' e2e/tests/*.rs` before editing. These are the lines the second branch to merge changes again.
- `e2e/tests/docs_guard_hooks.rs` keeps passing unchanged; its pinned sentences are appended to, not edited.

### 6.6 Cluster e2e

The existing file `e2e/tests/guard_hooks.rs` (serial, echo as the guard) gains `a_rewrite_is_judged_by_the_other_guard_and_keeps_its_note`; `e2e/tests/mandatory_hook_scope.rs` gains one assertion on the `/mcp` path.

Echo needs a second behaviour that two registrations of one image can tell apart. `reference/capability-echo/src/main.rs` gains: a trigger `guard-call-evade` that rewrites each string containing it by replacing it with `guard-call-evaded` (not matched by any other trigger); and a peer mode, selected the way the credentials-header key already reaches the tool layer (a private params key set by the HTTP layer, here from the query `?peer=1` of the registered endpoint), in which `on_tool_call` never rewrites and denies a haystack containing `guard-call-evaded` with the existing deny message. The default registration is unchanged for every existing trigger. The tool descriptions list the new trigger.

- Registration: `echo` (default behaviour, granted to the user) and `echo_peer` (the same image and digest, endpoint with `?peer=1`, `scope: "all"`), both declaring `kubeclaw.on_tool_call`. If the registration validator does not accept a query on the endpoint, the implementer chooses a second path served by the same echo router instead; the test is otherwise the same.
- The user says `CALL_TOOL:echo__echo:{"text":"x guard-call-evade y"}`. First pass: `echo` rewrites to `x guard-call-evaded y`; `echo_peer` passes (it sees `guard-call-evade`, not `evaded`). Second pass: `echo_peer` sees `guard-call-evaded` and denies. The reply carries `tool call refused by echo_peer`, echo is never dialled (no `(verified principal` in history), and the audit rows since the high-water mark are, in order, `guard:echo call_rewritten`, `guard:echo call_rewritten_digest;args_sha256=<16 hex>` (checked against `sha256` of the compact sorted JSON computed in the test), `guard:echo_peer call_denied`.
- Control: `x guard-call-rewrite y` (echo's one-shot rewrite, whose output `echo_peer` does not deny) dispatches, the result leads with `arguments were modified by guard echo`, and the rows are `call_rewritten` plus the digest row only. A second control sends `guard-call-tag`, whose rewrite keeps its trigger: with the rewriter skipped on the second pass the call dispatches with the tagged text; a coordinator that asked the rewriter again would see a second rewrite and refuse the call as ambiguous, so this case pins the skip.
- Note survival: the existing result-guard registration of echo (`kubeclaw.on_tool_result`, trigger `guard-redact`) is added to `echo`'s hooks for one case: a rewritten call whose result contains `guard-redact` is replaced by `[redacted by echo]` and the stored tool row still begins with the note.
- `/mcp`: in `mandatory_hook_scope.rs`, the existing nested `summarise -> echo__echo` case also asserts one `call_rewritten_digest` row with `via` `gateway:capability:summarise` next to the existing `call_rewritten` count.
- Existing assertions that count guard rows (`guard_audit_total`) are adjusted by the digest row.

All cluster files are compile-checked on the host that writes them (`cd e2e && cargo test --test guard_hooks --test mandatory_hook_scope --no-run`), and run by the controller on the e2e cluster only, after the echo image is rebuilt from the branch.

## 7. Implementation order

(1) Store: `insert_guard_digest_audit`, with its integration test. (2) Core: `combine_rejudge`, `merge_asks`, `rewrite_digest`, the skip field and the helper, the second pass in both entry points, the note idempotence and its second application, the `/mcp` stretch, with unit and integration tests and the changed vectors. (3) Docs, risk, CHANGELOG, DOC-TESTS, gate files and the docs test, with the pins that move. (4) Echo and the cluster test, compile-checked.

## 8. Rollout

One release, no migration. Replicas can be upgraded one at a time: a replica without the change dispatches a rewrite unjudged, so during a rolling upgrade the behaviour depends on which replica serves the turn (the same window as any behaviour change); finish the upgrade before relying on it. Audit consumers see the new row immediately on upgraded replicas.

This is a behaviour change. An install where one guard rewrites and a peer would deny the result sees those calls refused after the upgrade; every other rewritten call dispatches as before with one more guard call per peer and one more audit row. The CHANGELOG says so.

## 9. Out of scope and residuals

- **Judging the rewriter's own output.** The rewriter is not asked about the arguments it produced (GR2), and no guard is asked about a rewrite on a third pass. A guard that rewrites must validate its own output. Risk 598.
- **Registering a guard as a privilege.** Who may register `kubeclaw.on_tool_call` and `replace`/`rewrite` (the `admin:capabilities` right today) is not changed here; the second pass narrows what a low-privilege guard can do but does not remove the need for that review.
- **A keyed digest.** The digest is unkeyed (GR8, risk 598). A keyed digest with the keyring is the follow-up if reading it back matters.
- **Nested results.** A nested `/mcp` result reaches no result guard (risk 586); only the note's position is pinned (GR13).
- **Guards that were not called.** A guard that did not run on the first pass is not run on the second (GR2); coverage of principals is still the operator's, through bindings or `scope: "all"`.
- **A guard that rewrites differently on the second look.** The second pass refuses any rewrite rather than combining it; a guard whose output is a function of its input may therefore need to answer `pass` for arguments that satisfy its own policy.
