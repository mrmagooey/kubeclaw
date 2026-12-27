# v2 guard coverage for agent engines and durable cancel notices

Status: built; the cluster e2e passed 2/2 on a minikube cluster with Cilium (Rust plane). Paths are relative to the repository root. It adds one migration (`0129`, the `task` table only), one metric family, two additive members of the task-ended notification, one source-scan test file, one new section of the capability author guide ("Guarding an agent engine") and the INSTALL and PROJECT-STATE text that goes with them. It adds no RBAC rule, no network rule, no environment variable and no chart value. The only default that changes is how long and how often a capability is told that its task was cancelled or timed out, which is the point of the change.

## 1. Context and request

An agent engine that runs on KubeClaw (a capability that starts runs under its task, or whose own loop calls tools through the gateway) needs the guard and intercept behaviour an engine usually brings with it: a hook that can deny, rewrite or ask before a tool call; a hook that can redact a tool result; a policy for what an engine may reach; approval before the engine persists something; a signal when its task is cancelled; visibility of task progress; and the certainty that every inner tool call of a native run passes the same hooks.

Most of it exists. A reading of the tree (section 2) shows that every inner call of a native run goes through one admission and one result path, that guards, output rules, approvals and target scopes are built and tested, and that the gaps are narrower than the request assumed. The work is therefore:

- **Docs (A):** one place an engine author reads, with a hook-coverage matrix, the known gaps and the operator lever for each, and recipes. Two further items belong to it: what happens to a task handle returned inside a subagent run or a nested call (dropped), and the supported route for a gated call under a task (a background agent run with approvals, which parks).
- **Fixes (B):** (1) the notice that tells a capability its task was cancelled or timed out is retried for about 15 seconds and carries no cause; make it durable over 24 hours and add the end reason and the actor. (2) Nested `/mcp` results do not reach `on_tool_result` guards; document the lever (`apply_to_nested`) and the blind spot instead of building guard dispatch on nested results. (3) A source-scan test that pins where tool calls are dispatched, so a future dispatch site that skips the guards fails CI.

Not part of this change: the operator rule table, per-run output-rule scope, cancel events for observers other than the owning capability, admin views of task progress, kc-approval-ui pages (section 10).

## 2. Facts the design rests on (verified in the tree)

- **Guards.** `kubeclaw.on_tool_call` (deny, rewrite, ask) and `kubeclaw.on_tool_result` (pass, deny, replace) are capability-authored hooks (specs 2026-10-22 guard hooks, 2026-10-30 tool-call guard, 2026-11-12 tool-call ask). One chain covers every call: `admit_call`, then `execute_with`, then `finish_call` in `crates/coordinator/src/turn/mod.rs`. It serves turns, foreground and background runs, parallel calls, in-line background tools, sandbox exec, nested runs and `POST /v1/tool-calls`. Operator output rules (`admin:tool_output_rules`) redact or withhold at every result path and are pinned by `crates/coordinator/tests/tool_output_rules_source_scan.rs`.
- **Dispatch sites.** `dispatch_tool_call` (`turn/mod.rs`) has exactly one non-test caller, `execute_call`. `dispatch_external_tool_call` has exactly two: `execute_external` and `dispatch_tool_call` itself (its registry, capability and sandbox arm). Each of those three calls sits inside the closure argument of an `execute_with(` call. `execute_with` runs the closure and sets `dispatched` only in its `Prepared::Admitted` arm.
- **Gateway.** In `crates/coordinator/src/gateway/mcp.rs`, `after_charge` calls `guard_phase` and then `dial_call` in one function; `dial_call` has one caller; within `crates/coordinator/src/gateway/` the raw capability client calls (`call_tool_with_timeout`, `call_tool_at`) occur only inside `dial_call`. Outside that directory `call_tool` and `call_tool_with_meta` are legitimately called (the hook runner, the turn loop), so a scan of the gateway directory is the correct scope.
- **Nested results.** A nested `/mcp tools/call` result returned to a calling capability is not shown to `on_tool_result` guards. Output rules reach it only when the rule sets `apply_to_nested` (default `false`).
- **No keyring.** The coordinator binary refuses to start without `KUBECLAW_KEYRING_PATH` (`crates/coordinator/src/config.rs`), so a deployed coordinator always has a keyring. Only a coordinator embedded in another program can run with none; it then runs no hook at all and sends no capability notice.
- **Scope of `granted` guards.** A guard registered with `scope: "granted"` judges only principals that hold `invoke capability:<guard>` under the channel ceiling; a run on a channel whose ceiling lacks that grant (the API channel, for example) is not judged. `scope: "all"` judges every run.
- **Cancel notice today.** `crates/coordinator/src/task/sweep.rs` `notify_capabilities` (a leader duty, run by the task tick about every 5 seconds) takes up to `NOTIFY_BATCH = 10` rows from `store::task::pending_capability_notices` (`source = 'capability'`, status `cancelled` or `timed_out`, `cap_notified_at IS NULL`, `cap_notify_attempts < MAX_CAP_NOTIFY_ATTEMPTS`, ordered by `ended_at, id`), mints a claim-free identity token for the capability's audience, and calls `CapabilityClient::notify_task_ended(endpoint, token, external_id, status)` under a 5 second timeout. The client sends a JSON-RPC `notifications/cancelled` with `params.reason` = `task <status>` and `_meta["kubeclaw/task"]` = `{external_id, status}`. A failure runs `record_capability_notify_failure` (attempts + 1); the third failure ends the attempts, so a capability that is down for more than about 15 seconds never learns. `MAX_CAP_NOTIFY_ATTEMPTS = 3` is also the literal in the partial index `task_cap_notify_idx` (migration `0029`) and is asserted by `crates/store/tests/task.rs`. A missing capability or an upstream capability is marked notified without a call. With no keyring the function returns 0 and leaves rows untouched. A follower does nothing (leader gate). `on_task_complete` never fires on cancel, by its spec.
- **What the cancel writers store on a capability-source row** (every writer was read): a timeout (`timeout_overdue`) leaves `cancelled_by` and `cancel_reason` NULL, as the CHECK `task_cancel_shape` requires. `finish_cancel` writes `cancel_reason = 'cancelled'` and `cancelled_by = '<via>:<uuid>'` for: `cancel_owned_task` (a user's model-tool cancel) `tool:`; `admin_cancel_task` and the operator erase (`principal_erase.rs` through `cancel_task_as`) `admin:`; the self-erase through `cancel_task_as` `self:`; `agent_run_api` and `turn/agent/api.rs` `api:`; `cancel_task_labelled` a free label (`capability:<name>` from the agent-run paths). `cancel_removed_capabilities` writes `system:capability_removed` or `system:tasks_undeclared` as both `cancelled_by` and `cancel_reason`. The conversation-delete trigger (migration `0122`) writes `system:conversation_deleted` as both. The direct update in `store/src/principal_erase.rs` writes `cancelled_by = 'system:principal_erased'`, `cancel_reason = 'cancelled'`, and a later statement scrubs `conversation_ref` to `erased:principal`. A refused create is born cancelled with `cancelled_by = 'system:<reason>'` and `cancel_reason = <reason>` for `quota`, `anonymous` and `task_limit`; those rows have `source = 'capability'` and are notified today. `cancel_task_system` writes `system:<reason>` for its caller's reason (a start failure of an agent run; not a capability row in practice). `parent_ended`, `principal_disabled` and `agent_start_failed` never occur on a capability-source row.
- **Principal erase.** Erase requires the principal to be disabled first, cancels its running tasks (`admin:` or `self:`, or the direct update above), then scrubs the rows. A row is therefore recognisable as erased by `cancelled_by` = `system:principal_erased`, by the `self:` prefix, or by `conversation_ref = 'erased:principal'`.
- **Author guide today.** The text of "Cancellation and timeouts" (section 5g) says the capability is told "best-effort, at most three attempts" and shows the payload with `external_id` and `status`. The sentence under "Scope today" in the agent framework section says "there is no per-run policy object", which contradicts section 5q "The target scope".
- **Task handle in a run.** `crates/coordinator/src/turn/mod.rs` ignores a `kubeclaw/task` handle returned from a call made inside a subagent run (one warning in the log), and the nested `/mcp` path does not read `_meta` of a result at all. The capability's later `POST /v1/tasks/<id>/complete` then answers a bare, empty `404`, which the guide tells it to retry for 30 seconds.
- **Gated nested call under a task.** A gated `/mcp` call under a Task delegation is refused (`nested_approval::possible` requires a Turn-mode token and no run; accepted risk 498). A capability-started background run with `uses.agents[].approvals: true` parks on an approval and the user decides (spec 2026-12-22 capability run approvals).
- **Numbers.** The highest migration is `0128`; the highest accepted risk in `docs/PROJECT-STATE.md` is 581 (`grep -n '^5[0-9][0-9]\. ' docs/PROJECT-STATE.md`).

## 3. Requirements

| # | Area | Requirement |
|---|---|---|
| GC1 | Defaults | Without a cancelled or timed-out capability task nothing changes. For such a task the only changes are the retry window (24 hours with growing pauses, section 5), two additive members in the notification, and the metric. No environment variable, no manifest member, no RBAC rule. |
| GC2 | Docs section | `docs/capability-author-guide.md` gains `## Guarding an agent engine`, placed after `## Orchestration recipes` and before the agent framework section, with the content outline of section 8. |
| GC3 | Coverage matrix | The section contains a coverage matrix: one row per call path and one column per defence (section 8.2). Each cell is `yes`, `no`, `lever` (with the lever named) or `n/a`. Every cell is checked against code or an existing test when the docs are written. The nested-result row shows `on_tool_result` = `no` and output rules = `lever` (`apply_to_nested`); the section never says "all inner calls are covered" without that caveat. |
| GC4 | Known gaps | The section lists the known gaps, each with its operator lever (section 8.3): nested results and `on_tool_result`, no keyring, `granted` scope, the self-skip of a guard's own calls, the service-guards switch, `on_error: open` on an asking guard, the spilled-output preview, the capability pod's own traffic, and the unproven NetworkPolicy layer. |
| GC5 | Recipes | The section contains the recipes of section 8.4, including the parked agent-run route for a gated call under a task (risk 498) and the dropped task handle with the 30 second `404` guidance. |
| GC6 | Stale sentence | The sentence "there is no per-run policy object" in the agent framework section is replaced by a pointer to section 5q "The target scope" and to INSTALL "Task target scopes", and the section 5g text is corrected as GC17 and GC18 say. |
| GC7 | INSTALL | `docs/INSTALL.md` states, beside "Guard hooks" and the keyring text, that without a keyring no guard hook runs and no cancel notice is sent, names `scope: "all"` and `apply_to_nested` as the levers, states the cancel-notice window, retry rule and metric, and gains "Upgrading to durable cancel notices (migration 0129)" (GC21). |
| GC8 | PROJECT-STATE | A status row, a "Current numbers" bullet and accepted risks 582 to 586 (section 9). |
| GC9 | Forbidden words | A docs test fails if the new section contains any of the words the public docs avoid (the list lives in the test, which also checks the section for internal workflow wording). |
| GC10 | Migration | `crates/store/migrations/0129_cap_notify_next_at.sql` adds `task.cap_notify_next_at TIMESTAMPTZ NULL` and replaces the partial index `task_cap_notify_idx` by one without the attempts predicate (section 5.1). It is the only schema change. `e2e/gate/affected.map` gets `crates/store/migrations/0129* @full`. |
| GC11 | Due rows | A row is due when it is a capability task that ended `cancelled` or `timed_out`, is not closed (`cap_notified_at IS NULL`), ended within the last 24 hours, and has `cap_notify_next_at IS NULL OR cap_notify_next_at <= now()`. Rows are taken in the order `coalesce(cap_notify_next_at, ended_at), id` with the existing per-tick limit, so one unreachable capability cannot starve others. SQL in section 5.2. |
| GC12 | Backoff | After a failed attempt `cap_notify_attempts` is increased by one and `cap_notify_next_at` is set to `now() + cap_notify_delay_secs(attempts_before)` (database clock), where `cap_notify_delay_secs(n) = min(5 * 2^n, 600)` seconds for `n >= 0`, computed without overflow for every `i32`, with `n` the attempts before this failure (the first failure waits 5 seconds). It is a new pure function, not the task-event backoff (`lifecycle::backoff`, which caps at one hour). |
| GC13 | Counter meaning | `cap_notify_attempts` stays the exponent counter and no longer limits attempts. `MAX_CAP_NOTIFY_ATTEMPTS`, its use in `pending_capability_notices`, its docstring and the store test that asserts it are removed. |
| GC14 | Expiry | A capability task that ended more than 24 hours ago and is not closed is closed exactly once by one `UPDATE ... RETURNING` that sets `cap_notified_at = now()`; each returned row is counted `expired`. Expiry runs only on the leader, in batches of at most 500 rows per tick, and whether or not a keyring exists. `cap_notified_at` therefore means "closed" (delivered, expired or skipped); the store docstring says so. SQL in section 5.3. |
| GC15 | Skips | A row is closed without a call and counted `skipped` when: its principal is erased (`cancelled_by` = `system:principal_erased`, or a `self:` prefix, or `conversation_ref = 'erased:principal'`; no identity token naming that principal is minted), its capability no longer exists, or its capability is an upstream capability. With no keyring the sweep counts `skipped` for the due rows it declines and leaves them due until they expire. |
| GC16 | Leader and batch | The leader gate is checked first (a follower neither notifies nor expires). The order in one tick is: gate, expiry (up to 500), fetch due rows (up to `NOTIFY_BATCH`, 10), per row: skip rule, then call. The 5 second per-call timeout and the concurrent `join_all` over the batch stay. |
| GC17 | Payload | `_meta["kubeclaw/task"]` of the `notifications/cancelled` notification gains two members, `end_reason` and `actor`, with the closed vocabularies and the mapping of section 4. `params.reason` and the existing members keep their text. No identifier is added. The mapping reads the row's status, `cancel_reason` and the prefix of `cancelled_by` (never the id after the colon). |
| GC18 | Client | `CapabilityClient::notify_task_ended` gains two parameters (`end_reason: &str`, `actor: &str`); `HttpMcpClient`, the trait default, `FakeCapability` (which records the pair beside the existing notice tuple) and every test that calls it follow. `reference/capability-echo` records the `kubeclaw/task` object of a received notification so a cluster test can read it back. |
| GC19 | Metric | `kubeclaw_capability_cancel_notices_total{outcome}` with the closed outcomes `delivered`, `retried`, `expired`, `skipped`, registered with the other coordinator metrics, all four series present at 0, listed in INSTALL's metrics table. `retried` counts a failed attempt that was rescheduled. |
| GC20 | Delivery semantics | Delivery is at least once: the notification has no id, and a capability can see the same notice again after a leader change or after it processed a notice that it answered late. A capability dedupes on `(external_id, status)`. The author guide's "at most three attempts" sentence is replaced. The task of a disabled (not yet erased) principal is still notified: the notice concerns the capability's own task and its identity token is claim-free and audience-bound. A `conversation_deleted` cancel still notifies (the row keeps its conversation reference). A scrubbed or deleted row is gone and is not notified. |
| GC21 | Mixed versions | Rolling upgrade. An older leader never writes `cap_notify_next_at` and keeps its three-attempt rule; the new leader treats NULL as due. A row an older leader left at three attempts that ended within the last 24 hours is retried once more by the new leader. Because the 24 hour bound did not exist before, the first sweeps after the upgrade close every older undelivered row at once (a one-time `expired` count, taken in batches of 500). The migration is the only schema change. All three effects are stated in the INSTALL upgrade note. |
| GC22 | Dispatch scan | A source-scan test (`crates/coordinator/tests/dispatch_source_scan.rs`) pins the sites of section 6.1. |
| GC23 | Gateway scan | The same file pins the gateway sites of section 6.2, scoped to `crates/coordinator/src/gateway/`. |
| GC24 | Keyring | No new startup check: the coordinator binary already refuses to start without `KUBECLAW_KEYRING_PATH`. The new section and INSTALL say so, and state that a coordinator embedded in another program without a keyring runs no guard hook and sends no cancel notice. |
| GC25 | Progress and activity | The new section states today's status of task progress and run activity (the progress note is not in any admin view; activity is in memory per coordinator process; the task tree is two filtered lists) and says the admin views are a separate piece of work. The new cancel members are a different surface from admin views of `cancelled_by` and `cancel_reason`, which stay hidden. |
| GC26 | Nested results | Documented, not built: the new section and INSTALL name `apply_to_nested` as the engine-facing lever and the guard blind spot as accepted risk 586. The default of `apply_to_nested` does not change. |
| GC27 | Task handle docs | The section states that a task handle returned from a call inside a subagent run, or from a nested `/mcp` call, is dropped with a server-side warning only; that the later completion answers an empty `404`; and that a capability does not retry that `404` past 30 seconds. |
| GC28 | Gated call docs | The section states the supported route for a gated call under a task: start a background agent run with `approvals: true`; it parks and the user decides; with the risk 498 cross-reference. |
| GC29 | Tests | Unit, integration, cluster (the cluster test ran 2/2 on a minikube cluster with Cilium, Rust plane) and docs tests as listed in section 9; every refusal, skip and expiry test is mutation-checked. |
| GC30 | Out of scope | The items of section 10. |

Coverage of the design decisions: where the docs live and what they hold (GC2 to GC9); durability (GC10 to GC16, GC21); payload and vocabulary (GC17, GC18); observability (GC19); semantics and edge cases (GC20, GC15); pinning (GC22, GC23); flags and deferrals (GC24 to GC28, GC30).

## 4. The end reason and actor table (GC17)

`end_reason` is one of `deadline`, `cancelled`, `capability_removed`, `tasks_undeclared`, `conversation_deleted`, `refused`, `other`. `actor` is one of `user`, `operator`, `capability`, `system`. The mapping is a pure function of `(status, cancel_reason, prefix of cancelled_by)`; the prefix is the text before the first `:`; the text after it is never read.

| status | `cancel_reason` | `cancelled_by` | `end_reason` | `actor` | writer |
|---|---|---|---|---|---|
| `timed_out` | NULL | NULL | `deadline` | `system` | `timeout_overdue` |
| `cancelled` | `cancelled` | `tool:<id>` | `cancelled` | `user` | `cancel_owned_task` (a user's model-tool cancel) |
| `cancelled` | `cancelled` | `admin:<id>` | `cancelled` | `operator` | `admin_cancel_task`, operator erase |
| `cancelled` | `cancelled` | `api:<id>` | `cancelled` | `user` | `cancel_task_as` from the agent-run API (agent rows in practice; defensive) |
| `cancelled` | `cancelled` | `self:<id>` | not notified (skipped, GC15) | | self-erase |
| `cancelled` | `cancelled` | `system:principal_erased` | not notified (skipped, GC15) | | direct update in `principal_erase.rs` |
| `cancelled` | `capability_removed` | `system:capability_removed` | `capability_removed` | `operator` | `cancel_removed_capabilities` |
| `cancelled` | `tasks_undeclared` | `system:tasks_undeclared` | `tasks_undeclared` | `operator` | `cancel_removed_capabilities` |
| `cancelled` | `conversation_deleted` | `system:conversation_deleted` | `conversation_deleted` | `user` | trigger `cancel_tasks_of_conversation` |
| `cancelled` | `quota`, `anonymous` or `task_limit` | `system:<reason>` | `refused` | `system` | born-cancelled create |
| anything else | | | `other` | `system` | catch-all, including `capability:<name>` labels, `cancel_task_system` reasons and any value a future writer stores |

`capability` is reserved for a capability cancelling its own task if such a writer appears; nothing stores it today and the table has no row that yields it. Values never stored on capability rows (`parent_ended`, `principal_disabled`, `agent_start_failed`, `capability:<name>` as a cause of a notified end) are not listed beyond the catch-all. The skip rule (GC15) is evaluated before the mapping, so the `self:` and `system:principal_erased` rows never reach it. A table test pins the mapping against what each real writer stores (section 9.2), and pins that `self:` is written only by self-erase and that a user's own cancel is `tool:`.

## 5. Data and flow

### 5.1 Migration `0129`

```sql
ALTER TABLE task ADD COLUMN cap_notify_next_at TIMESTAMPTZ NULL;
DROP INDEX task_cap_notify_idx;
CREATE INDEX task_cap_notify_idx ON task (ended_at)
    WHERE source = 'capability' AND status IN ('cancelled', 'timed_out') AND cap_notified_at IS NULL;
```

No row is rewritten. The old partial index excluded rows with three attempts; the new one holds every undelivered ended capability task, which is bounded: rows leave it when closed, and the expiry closes everything older than 24 hours. The due query reads the index by `ended_at` within the last 24 hours and filters on `cap_notify_next_at`, so its cost is bounded by the number of undelivered notices of the last day. The index serves the expiry statement (`ended_at <= now() - 24 hours`) the same way. A previous binary's query (`... AND cap_notify_attempts < 3 ORDER BY ended_at, id`) still works against the new index. Rolling the migration back is the pre-upgrade dump; the column is ignored by the previous binary.

### 5.2 Due query (GC11)

```sql
SELECT <COLS> FROM task
WHERE source = 'capability' AND status IN ('cancelled', 'timed_out')
  AND cap_notified_at IS NULL
  AND ended_at > now() - make_interval(hours => $2)          -- 24
  AND (cap_notify_next_at IS NULL OR cap_notify_next_at <= now())
ORDER BY coalesce(cap_notify_next_at, ended_at), id
LIMIT $1                                                       -- NOTIFY_BATCH
```

The window is the constant `store::task::CAP_NOTIFY_WINDOW_HOURS = 24`. `COLS` gains `cap_notify_next_at` (field `TaskRow.cap_notify_next_at: Option<DateTime<Utc>>`, every `TaskRow` literal sets it).

Failure bookkeeping (GC12), `record_capability_notify_failure(pool, id, delay_secs)`:

```sql
UPDATE task SET cap_notify_attempts = cap_notify_attempts + 1,
                cap_notify_next_at = now() + make_interval(secs => $2)
WHERE id = $1 AND cap_notified_at IS NULL
RETURNING cap_notify_attempts
```

The caller passes `cap_notify_delay_secs(row.cap_notify_attempts)` with the attempts read in the batch. The function (in `crates/store/src/task.rs`) is `pub fn cap_notify_delay_secs(attempts_before: i32) -> i64`: `5i64 << attempts_before.clamp(0, 30)` capped at 600. Values: 0 gives 5, 1 gives 10, 2 gives 20, 3 gives 40, 4 gives 80, 5 gives 160, 6 gives 320, 7 and above give 600. Over 24 hours a row that never succeeds is tried about 150 times.

### 5.3 Expiry (GC14)

```sql
WITH due AS (
  SELECT id FROM task
  WHERE source = 'capability' AND status IN ('cancelled', 'timed_out')
    AND cap_notified_at IS NULL
    AND ended_at <= now() - make_interval(hours => $2)
  ORDER BY ended_at, id LIMIT $1 FOR UPDATE SKIP LOCKED)
UPDATE task SET cap_notified_at = now() FROM due WHERE task.id = due.id
RETURNING task.id
```

`store::task::expire_capability_notices(pool, limit) -> anyhow::Result<u64>`; the sweep calls it with 500 and adds the count to the `expired` outcome. A second call returns 0 for the same rows, which is the exactly-once property.

### 5.4 The sweep (GC15, GC16)

`notify_capabilities` in `task/sweep.rs` becomes: leader gate (else 0); `expire_capability_notices(500)` and the `expired` count; fetch due rows (10); with no keyring, return without a call and without counting (the rows stay due); otherwise per row (concurrently): erased rule, capability lookup, upstream check, token mint, `notify_task_ended` under 5 seconds. Delivered: `mark_capability_notified`, `delivered`. Failed or timed out: `record_capability_notify_failure`, `retried`. Closed without a call: `mark_capability_notified`, `skipped`. A row whose own bookkeeping errors is counted as a failed attempt as today, so it leaves the batch. New logic lives in `crates/coordinator/src/task/cap_notice.rs` (the mapping, the erased test, the outcome counter) so `notify_capabilities` and `notify_one` stay under the function-length ratchet.

With no keyring the rows stay due and nothing is counted while they wait; each is counted once, `expired`, when the window passes. `skipped` counts only rows closed without a call (GC15). This is documented, not hidden.

### 5.5 The notification

```
{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"reason":"task cancelled",
 "_meta":{"kubeclaw/task":{"external_id":"<id>","status":"cancelled","end_reason":"cancelled","actor":"user"}}}}
```

A capability written against an older coordinator never sees the two members; a capability must treat them as optional and unknown values as `other`/`system`.

## 6. The pinned dispatch sites

### 6.1 Turn dispatch (GC22)

In `crates/coordinator/src/turn/` (non-test code, comments and string literals blanked first, as `tool_output_rules_source_scan.rs` does):

- `dispatch_tool_call(` is called exactly once, from `execute_call`.
- `dispatch_external_tool_call(` is called exactly twice: from `execute_external` and from `dispatch_tool_call`. No other file under `crates/coordinator/src/` calls either function.
- Each of the three call sites lies textually inside the parenthesised argument list of an `execute_with(` call (the closure), except the one inside `dispatch_tool_call`, which lies inside `dispatch_tool_call`'s own body and is reachable only through the first rule.
- In `execute_with`, `dispatched.store(true` and the closure invocation `dispatch(` each occur once, both after `Prepared::Admitted` and before `Prepared::Refused`, so only an admitted call dispatches.
- The scan has a positive control: a synthetic source with a second caller or a call outside a closure makes the matcher report it.

### 6.2 Gateway dispatch (GC23)

In `crates/coordinator/src/gateway/` only:

- In `after_charge`, `guard_phase(` occurs before `dial_call(` (byte offsets in the function body).
- `dial_call(` has exactly one non-test caller (`after_charge`); `guard_phase(` exactly one.
- `call_tool_with_timeout(` and `call_tool_at(` occur only inside `dial_call`, and no other raw client call (`call_tool(`, `call_tool_with_meta(`) occurs anywhere in the gateway directory.

## 7. Texts

- Metric help: `Capability task-ended notices by outcome: delivered, retried (a failed attempt that was rescheduled), expired (older than 24 hours and never delivered), skipped (closed without a call).`
- Log line on a failed attempt (existing text kept, field `attempts` kept): `a capability did not accept a task-ended notification`.
- Guide section sentence replacing "at most three attempts": `You are told with one JSON-RPC notification; if your endpoint does not accept it, KubeClaw retries with growing pauses (5 seconds, doubling, at most 10 minutes) for 24 hours from the end of the task, then gives up. Delivery is at least once: dedupe on external_id and status.`
- Notice members text: `end_reason` is one of `deadline`, `cancelled`, `capability_removed`, `tasks_undeclared`, `conversation_deleted`, `refused`, `other`; `actor` is one of `user`, `operator`, `capability`, `system`.

## 8. Docs to change

### 8.1 Where

- `docs/capability-author-guide.md`: the new section (placement of GC2); the "Cancellation and timeouts" text of section 5g (payload block with the two members, the vocabulary, the retry and window text, at-least-once, the keyring note); the "Scope today" sentence (GC6); the section 5q or 5n-4 cross-links where they exist.
- `docs/INSTALL.md`: GC7; the metrics table row; line "the capability is notified best-effort, three attempts" in the admin task cancel text becomes "notified, retried for 24 hours".
- `docs/PROJECT-STATE.md`: GC8. `CHANGELOG.md` `[Unreleased]`: Added (the two notice members, the metric, the guide section), Changed (the notice is retried for 24 hours), Operator change (migration `0129`, the one-time expiry). `docs/DOC-TESTS.md`: one entry for `docs_guard_coverage.rs`. `e2e/gate/no-cluster.txt`: `docs_guard_coverage`.

### 8.2 The coverage matrix

Columns: `on_tool_call` guard, `on_tool_result` guard, operator output rules, approvals, target scope. Rows (call paths): a model turn call (built-in, registry, capability, sandbox, agent outer call); calls in a parallel segment; inner calls of a model-started foreground run; inner calls of a model-started background run; inner calls of a capability-started background run; an in-line background tool inside a run; sandbox exec; `POST /v1/tool-calls`; a nested `/mcp` call in user mode; in task mode; in service mode; a task result delivered in a follow-up turn; the capability pod's own traffic (its own model turn, egress, `/v1/messages`). Cell values are those established by the tree reading in section 2 and the specs it names (for example: nested rows have `on_tool_result` = `no` and output rules = `lever`; `ask` in a capability-started run = `yes` only with `approvals: true`; target scope = `yes` for network calls of capability-started runs and the tasks they create, `n/a` for nested calls and `no` for the pod's own traffic). Each cell names the test or code that supports it in the writing notes; the docs test pins the row labels, the column labels and the nested-result and no-keyring cells.

### 8.3 Known gaps and levers

| Gap | Lever |
|---|---|
| Nested `/mcp` results reach no `on_tool_result` guard | `apply_to_nested: true` on the output rule (reaches the result); keep the native loop; risk 586 |
| No keyring (an embedded coordinator only; the binary refuses to start without one): hooks and cancel notices are skipped | set `KUBECLAW_KEYRING_PATH`; risk 584 |
| `granted` guard misses runs on channels whose ceiling lacks the grant | register the guard with `scope: "all"` (needs `admin:roles`); risk 585 |
| A capability's own guard never judges its own `/mcp` calls | a separate guard capability; risk 499 |
| `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` reopens service-mode calls | leave it unset; risk 499 |
| `on_error: open` on an asking guard drops its `ask` when it crashes | use `on_error: closed` for guards that ask |
| A spilled output file is not shown to `on_tool_result` beyond the 16000-character preview | output rules on the preview; do not rely on a guard for large output |
| The capability pod's own traffic is not scoped or guarded | the egress catalog and profile; the optional per-task NetworkPolicy (its cluster test has run and passed on Cilium with the Envoy data plane; other CNIs are untested) |
| A guard cannot tell whether its `ask` is answerable | read `agent_started_via` and the run's `approvals` setting; ask only where `approvals: true` |

### 8.4 Recipes

1. A guard for deny, rewrite and ask (`kubeclaw.on_tool_call`): scope, `on_error`, the payload (`tool`, `source`, `turn_kind`, `agent_started_via`, `task_id`, `target_scope`), correlation through `kubeclaw/agent_run_id`.
2. Redacting a result: by operator rule (`tools`, `apply_to_nested`, `rich: drop`) versus by `on_tool_result` guard; rules run before guards.
3. Scoping a task: `target_scope` on the first background start, `uses.agents[].scoped`, what a scope does not cover; the egress catalog.
4. Approval before an engine persists something: `approval_tools`, `requires_approval`, sandbox approval modes, a guard `ask` for argument-dependent cases; there is no "finding" kind and annotation-driven approval is refused, so the engine lists its persisting tools.
5. Cancellation signals: the notice (section 5g), the late-completion `409`, reading the run, the new members and at-least-once handling.
6. The parked agent-run route for a gated call under a task (GC28, risk 498).
7. The dropped task handle (GC27): start a task from a model turn; inside a run or a nested call the handle is dropped; do not retry the empty `404` of the completion for more than 30 seconds.
8. Progress and activity today (GC25).

## 9. Tests

Levels that do not apply: the guide section, INSTALL, PROJECT-STATE and CHANGELOG changes are docs only, tested by string-presence tests, not by running code. The dispatch scan is a unit-level source scan; it has no cluster counterpart. The only part that touches a real cluster is the end-to-end notice (`cancel_notices`), which ran 2/2 on a minikube cluster with Cilium (Rust plane).

### 9.1 Unit (no database, no cluster)

- `crates/store/src/task.rs`: `cap_notify_delay_table` (0 to 7 and the cap), `cap_notify_delay_saturates` (every attempts value from -5 to 200, and `i32::MAX` and `i32::MIN`, never panics and never exceeds 600).
- `crates/coordinator/src/task/cap_notice.rs`: `end_reason_actor_table` (every row of section 4, including each catch-all), `the_mapping_ignores_the_id_after_the_prefix`, `an_unknown_prefix_and_a_missing_value_are_other_system`, `erased_rows_are_recognised` (`self:`, `system:principal_erased`, `erased:principal`, and not `admin:` or `tool:`), `the_outcome_counter_renders_four_closed_series_at_zero`.
- `crates/coordinator/src/capability/mcp.rs`: `task_ended_body_carries_end_reason_and_actor_and_keeps_params_reason`.
- `crates/coordinator/src/metrics.rs`: the family is in the rendered names list.

### 9.2 Integration (real Postgres)

- Store `crates/store/tests/cap_notice.rs` (new): `migration_0129_adds_the_column_and_replaces_the_index` (nullable column; the index definition has no `cap_notify_attempts` and has `cap_notified_at IS NULL`), `due_rows_follow_the_window_and_next_at` (a NULL `next_at`, a future one, a past one, a row ended 25 hours ago, a closed row, a completed task, a job row), `a_row_left_at_three_attempts_by_an_older_leader_is_due_again` (attempts 3, `next_at` NULL, ended 1 hour ago), `ordering_is_by_next_at_or_ended_at_among_due_rows` (limit 2: rows pushed into the future do not block later rows), `a_failure_sets_attempts_and_next_at_on_the_database_clock`, `a_failure_on_a_closed_row_changes_nothing`, `expiry_closes_each_old_row_exactly_once` (second call returns 0), `expiry_respects_the_batch_limit_and_touches_only_old_undelivered_capability_rows`.
- Coordinator `crates/coordinator/tests/cap_notice_writers.rs` (new): `every_writer_maps_as_the_table_says` runs each real writer on a capability row (`cancel_owned_task`, `admin_cancel_task`, `cancel_task_as` with `api`, `cancel_task_labelled` with `capability:x`, `cancel_task_system`, `cancel_removed_capabilities` for both a removed manifest and a manifest without `uses.tasks`, a conversation delete, `timeout_overdue`, a born-cancelled create for `quota`, `anonymous` and `task_limit`) and maps the stored row; `self_is_written_only_by_self_erase` (a scan of non-test callers of `cancel_task_as`: the erase path passes `actor.via()`, the API paths pass `"api"`, nothing else passes `"self"`) and `a_users_own_cancel_is_tool`.
- Coordinator `crates/coordinator/tests/background_tasks_sweeper.rs` (existing, changed and extended): `a_failing_notification_is_retried_three_times_then_dropped` is replaced by `a_failing_notification_is_retried_with_growing_pauses_and_not_early` (one attempt per due time, the next not before `next_at`, the delay grows and caps at 600); `a_capability_down_for_several_attempts_then_up_still_gets_the_notice`; `the_notice_carries_end_reason_and_actor` for a user cancel, an operator cancel, a timeout and a removed capability; `a_notification_whose_bookkeeping_fails_is_counted_and_does_not_block_the_rows_behind_it` is adjusted (the poison rows are pushed out after one failure and the good row is notified on the next tick); `rows_past_the_window_expire_once` (with and without a keyring, no call made, the row closed, a second tick changes nothing); `with_no_keyring_the_rows_stay_due_and_are_skipped_counted`; `an_erased_principals_task_is_closed_without_a_token` (the three markers; the keyring mints nothing, checked through the fake's recorded tokens); `a_disabled_principals_task_is_still_notified`; `a_conversation_deleted_cancel_still_notifies` (the existing deletion test extended); `an_upstream_or_removed_capability_is_closed_as_skipped`.
- Coordinator `crates/coordinator/tests/leader_duties.rs` (existing): `a_follower_neither_notifies_nor_expires`.
- Coordinator `crates/coordinator/tests/cap_notice_metrics.rs` (new, one test function so the process-wide counters have exact deltas): delivered, retried, expired and skipped each move by the expected amount for one scripted scenario.
- Coordinator `crates/coordinator/tests/capability_mcp.rs` (existing): the notification test asserts the two new members and `params.reason`; `notify_task_ended_failures_are_typed` and the lifecycle test follow the new signature.
- Coordinator `crates/coordinator/tests/dispatch_source_scan.rs` (new): the scans of section 6, each with a positive control.

### 9.3 Cluster e2e (`e2e/tests/cancel_notices.rs`, one file)

`a_cancelled_task_notice_reaches_the_capability_with_end_reason_and_actor`: the echo capability starts a task, a user cancels it, the test reads the recorded `kubeclaw/task` object through echo's `cancel_events` tool and asserts `end_reason: "cancelled"`, `actor: "user"`, and that it arrives once. Needs the echo change of GC18 and an `e2e/gate/affected.map` block. Compile-checked on the host that writes it (`cd e2e && cargo test --test cancel_notices --no-run`), not run without a cluster.

### 9.4 Docs tests (no cluster)

- New `e2e/tests/docs_guard_coverage.rs` (listed in `e2e/gate/no-cluster.txt`): the heading and placement; the matrix header, the row labels and the pinned cells (nested `on_tool_result` = no, nested output rules = lever `apply_to_nested`, no keyring); the nine gaps and their levers; the recipes (including the `approvals: true` route with risk 498, the dropped handle and the 30 second `404` line); the corrected "Scope today" sentence (and that "no per-run policy object" is gone); the cancellation text (the two members, both vocabularies, 24 hours, at least once, the keyring note, and that "at most three attempts" is gone); INSTALL (keyring statement, levers, window, metric row, upgrade note with its three effects); PROJECT-STATE row, "Current numbers" bullet, risks 582 to 586; the changelog; the forbidden words in the new section (GC9); and that the progress and activity paragraph names the deferral.
- Risk pins that move together (section 9.5).

### 9.5 Pins that move

`e2e/tests/docs_governance.rs` (range `481..=581` becomes `481..=586`, highest 586), `docs_runtime_safety.rs` (highest 586), `install_render.rs` (the first unused risk becomes 587 and `582-586 in docs_guard_coverage.rs` joins the list), `docs_task_budgets.rs` (the equality `highest_risk == 581` becomes `>= 581`; its pinned bullet text is untouched). The new "Current numbers" bullet is separate from the task budgets bullet, so its pinned text stays valid. Re-check with `grep -n 'highest_risk' e2e/tests/docs_*.rs` before editing.

## 10. Out of scope and residuals

- An operator-written rule table for guards, per-run or per-capability output-rule scope, and cancel events for observers other than the owning capability.
- Admin views of the task progress note and of `cancelled_by` and `cancel_reason`, activity that survives a restart, a task tree endpoint and kc-approval-ui pages (task progress and run activity in admin views and the UI; later work).
- Guard dispatch on nested results (it stays a documented gap, GC26); changing the default of `apply_to_nested`.
- A notice id for exact-once delivery; a new outbox; notices for model tasks or Jobs.
- Waking a task on a gated nested call (the task-mode approval retry shape), and the other open feature requests.

## 11. Rollout

- One release. Replicas can be upgraded one at a time (GC21). Defaults change only for the notice described in GC1.
- Implementation order, each step compiling and gated on its own: (1) migration `0129`, the due, expiry and failure functions and the delay function; (2) the mapping, the payload, the client signature, the fake and the echo recorder; (3) the sweep wiring, the skips and the metric; (4) the dispatch scan; (5) the cluster e2e file; (6) the docs, risks and docs tests.
