# V2 gateway gaps G4 to G15

Status: design, 2026-12-10 (revision 2, after a coherence review). This spec closes the gateway review findings G4 to G15, which risk 500 lists. Cycles C1 to C9 are in `docs/specs/2026-12-07-v2-tool-execution-hardening.md`, and C9 closed G1 to G3.

**User request (verbatim):** "Fix them all and run the e2e files". "Them" are G4 to G15 as listed in the previous answer.

## 1. Findings

Each finding has a code map entry (file:line).

- **G4 (P2):** LLM proxy calls (`/v1/messages`, `/v1/embeddings`, `/v1/chat/completions`) are not cancelled when their turn or task ends.
- **G5 (P2):** `/mcp` `tools/list` is uncached and uncharged, and fans out to every entry of an unbounded `uses.capabilities`.
- **G6 (P2):** `ListingCache` keeps expired entries until its count bound evicts them, and its epoch comment is wrong.
- **G7 (P2):** `/v1/messages` forwards provider-executed and typed tools, and `mcp_servers`, without checking them.
- **G8 (P2):** refusal audit rows are not rate-limited.
- **G9 (P3):** a pinned tool re-lists on every call before the charge.
- **G10 (P3):** the `/mcp` deadline does not count guard time.
- **G11 (P3):** nested output rules skip `structuredContent` keys and numbers.
- **G12 (P3):** the listing cache key omits channel and conversation, but the listing identity carries both.
- **G13 (P3):** the usage budget is checked before a call and charged after it, so concurrent calls can overshoot.
- **G14 (P3):** service mode has no nested-call budget.
- **G15 (P3):** `notifications/cancelled` is ignored.

## 2. Decisions

### Cycle C10: call lifecycle and listing (G4, G5, G6, G9, G10, G12, G15)

**D1 (G4): cancel LLM proxy calls at turn or task end.**

The end signal:
- A helper `end_signal(state, claims) -> EndSignal` lives beside `mcp::dial_until_end`. `dial_until_end` is refactored to use it, so the two cannot drift.
- **Turn mode:** `LiveTurns::subscribe_end`. If that returns `None` (the turn has already ended), the helper resolves at once.
- **Task mode:** one `tokio::time::interval_at(now + task_poll_interval, task_poll_interval)` per request, so the first poll happens one period in rather than at once. Each tick runs one `running_task` query. Stream chunks never trigger a query.
- **Service mode:** the signal never resolves.

Non-streaming calls:
- `perform` selects the upstream request plus the buffered read against the signal.
- If the signal wins, the call returns `Reason::TurnEnded` or `TaskEnded`, which are existing reasons.

Streaming calls:
- The `tee` stream selects each upstream chunk against the same signal.
- When the signal wins, the stream stops after the last complete SSE block already sent.
- It then emits one terminal SSE `error` event in the route's own error shape: Anthropic `{"type":"error","error":{"type":"api_error","message":"turn ended"}}`, and the chat route's OpenAI error object. Then the stream closes.
- The client sees a 200 response followed by an error event, the same as an upstream mid-stream error.
- The stream guard records the usage already scanned and releases D11's reservation.

Scope and metrics:
- The same signal covers `/v1/messages`, `/v1/embeddings` (non-streaming) and `/v1/chat/completions`.
- Request metrics gain the outcome `turn_ended` or `task_ended` for these.

**D2 (G5): bound `tools/list`.**

Manifest cap:
- `uses.capabilities` gets `maxItems: 32` in both manifest schemas.
- `MAX_USES_CAPABILITIES = 32` is added in `uses_name_errors`, following the `MAX_USES_AGENTS` pattern.
- A stored manifest over the cap still works:
  - `tools/list` lists only the first 32 in sorted order and warns once per capability epoch.
  - `tools/call` to a capability past the 32nd is refused `not_declared`, so the two agree.
  - Re-registering such a manifest fails validation, so any edit to it, however unrelated, is refused until the list is trimmed. This is accepted and stated in the CHANGELOG.

Cache:
- Each callee's listing comes from the shared `ListingCache`: the same key, 10 s TTL, single-flight and 2 s failure memo as `tools/call`.
- The bound is at most one listing dial per (callee, principal, epoch) per 10 s, plus a failure retry every 2 s.
- A cache hit records no health observation, the same as a `tools/call` hit.
- Pinned-tool freshness is unaffected. Pins are checked only in `tools/call`, by D4's path.

Concurrency: at most 8 listing dials run at once (`buffer_unordered(8)`).

Residual cost, accepted:
- Each `tools/list` still does one registry read and one `policy.authorize` per declared callee. That is at most 32 per call, and `authorize` writes its own audit rows.
- The cost is bounded by the cap, the per-caller `/mcp` concurrency (8) and D12 for service mode.
- `tools/list` stays uncharged, as documented.

Metric: `kubeclaw_gateway_listing_total{result="hit|miss|failed"}`.

**D3 (G6): sweep expired cache entries, and fix the comment.**
- `ListingCache::cell()` removes every entry whose slot has expired before it creates a new one. It checks with `try_lock`, and keeps a cell that is locked because it is in use. Size eviction follows.
- An idle cache keeps its expired entries until the next miss. That is accepted: at most 1024 entries.
- The corrected comment says the epoch changes on registration (a new or changed manifest, endpoint included), not on a health transition. A listing is therefore reused across health transitions within its TTL.
- The same correction goes into `listing.rs`, `docs/capability-author-guide.md`, CHANGELOG and spec row C2-3.

**D4 (G9): pre-check the budget before a pinned listing.**

Before the pinned re-list, a non-consuming check refuses a call the charge would refuse. It gives the same reason and does no dial. It checks:
- **Turn budget:** `nested_calls` against the maximum. A turn that is not live is `turn_ended`.
- **Task budget:** a new read-only store call, `kubeclaw_store::task::task_budget_remaining`.
- **Quota:** `quota::would_allow`.

Notes:
- It costs one extra DB read for task mode, plus the quota read, but only on pinned tools.
- The real charge at step 8 is unchanged and atomic. The pre-check can race, so a handful of dials can still slip through. That is accepted, because the pre-check only reduces the dial rate.

**D5 (G10): count guard time in the deadline, and fail cleanly when time runs out.**

Deadline plumbing:
- `run` already holds `started`, `mcp_deadline` and the task-local `Stretch`.
- A task-local `Deadline { at: Instant }` is added and recomputed from `started + mcp_deadline + stretch.ms` whenever the stretch changes.
- `deadline_remaining()` reads it.

Guard time:
- `guard_phase` computes `max_guard_budget`, the largest `hook_budget` of the guard rows that will run, and 0 when there are none.
- `run_phase_in`'s row list is exposed through a function returning that maximum.
- While the guards run, `guard_phase` holds `stretch_deadline(max_guard_budget)`. On drop, including a D7 cancel or a turn end during the guards, the stretch refunds the time it did not use.

The dial:
- The capability client gains a per-call timeout: `call_tool_with_timeout(.., timeout)`, the existing call with its reqwest timeout replaced per request.
- `tools_call` passes `min(CAPABILITY_CALL_TIMEOUT, deadline_remaining() - 1 s)`.
- Floor: guards run after the charge (step 8), so the floor is checked after the charge too. If less than 2 s remains once the guards finish, the call ends without dialling as a clean `isError` with the new exit `CODE_DEADLINE` and the text "the call had no time left after its guards". The quota unit and nested budget the call was charged stay spent.
- A dial that times out after the charge returns the new exit `CODE_CALL_TIMED_OUT`, an `isError` tool result with the text "the capability did not answer in time".
- Both exits are counted in `record_tool_call` (outcomes `deadline` and `timed_out`) and write a refusal audit row through `tool_exit`. A timed-out dial is a health failure observation, the same as today's listing timeout.

**D6 (G12): mint listing identities without channel or conversation.**
- `identity_for` gets a `listing: bool` parameter. Listings, both `tools/list` and the `tools/call` validation listing, mint the identity with no channel and no conversation, the same form service mode uses.
- The actual call (`callee_identity`) keeps the full context.
- The key (capability, principal, epoch) is then complete.
- Contract change, in the CHANGELOG and author guide: a callee's `tools/list` must not depend on channel or conversation, because it never sees them.
- Tests to revisit:
  - `tools_list_tokens_stay_claim_free_even_for_a_declaring_callee` (stays true);
  - `a_callee_gets_claims_per_its_own_declaration_for_the_original_principal`, which applies to calls only.

**D7 (G15): honour `notifications/cancelled`.**

The registry:
- `GatewayState.inflight: Mutex<HashMap<CallKey, (u64 /*seq*/, CancellationToken)>>`.
- `CallKey = (sub, via, scope, depth, rpc_id)`:
  - `scope` is `turn:<id>`, `task:<id>` or `service`;
  - `depth` is the token depth;
  - `rpc_id` is the JSON-RPC id, normalised: a number keeps its decimal text, a string becomes `s:<string>`, and any other type is not registered.
- `tools_call` registers its entry before step 7.
- If the key is already live, the second call runs unregistered, so it cannot be cancelled, and a debug log records it. The first registration is never displaced. The author guide states this: a caller that reuses an in-flight JSON-RPC id loses cancellation for the second call.
- The drop guard removes the entry only if its `seq` still matches.

Cancelling:
- The call's work selects against the token, after the turn or task end watch.
- `notifications/cancelled` is admitted as today (`admit_session`, which verifies the token). It builds the key from the notifying caller's own claims and `params.requestId`, normalised the same way, and cancels a match.
- A missing, unknown, already-finished, wrongly typed or foreign key has no effect. The reply is always 202.

Binding:
- Turn and task scopes bind the key to one user's turn or task.
- Service scope binds it to the capability's service principal, which is one trust domain.
- Any holder of that capability's service token is the same caller, and this is documented.

Result:
- A cancelled call returns the existing `CODE_CANCELLED` exit with the text "the caller cancelled the call".
- `record_tool_call` counts it with outcome `client_cancelled`.
- The callee receives `notifications/cancelled` through the existing `SessionGuard` drop.

The registry is bounded by the `/mcp` in-flight pools and is per replica.

### Cycle C11: policy and accounting (G7, G8, G11, G13, G14)

**D8 (G7): refuse provider server tools and typed tools by default.**

`/v1/messages` validation is extended. Each violation is a 400 `invalid_request_error` with a specific message, and the request never reaches the upstream. The rules:
- **Top-level keys:** compared under `wire::fold_key`. Any key that folds to `mcp_servers` is refused. Any key that folds to `tools` must be exactly `tools`.
- **`tools` shape:** if present, it must be an array of objects.
- **Keys inside each tool:** checked for duplicates and case-folded duplicates with the existing `fold_key` machinery, through a new visitor for `tools[]` entries. A key that folds to `type` must be exactly `type`.
- **`type`, when present,** must be a non-empty string:
  - `custom` (exact match) is allowed;
  - any other value is allowed only if it starts with a prefix in `KUBECLAW_GATEWAY_MESSAGES_SERVER_TOOLS`. The match is case-sensitive.
- **An entry without `type`** is a user-defined tool and is allowed.

What it refuses by default:
- provider-executed tools (`web_search_*`, `web_fetch_*`, `code_execution_*`);
- client-executed typed tools (`bash_*`, `text_editor_*`, `computer_*`, `memory_*`).

Operators allow either kind by prefix.

Unchanged:
- The body is forwarded byte for byte: the request is refused, never rewritten.
- `tool_choice` cannot add tools.
- `anthropic-beta` is not forwarded today (only `anthropic-version` is), so header-enabled server features are already closed.
- **Chat (amended 2026-12-10, during C11 task 1).** The original premise was wrong: `/v1/chat/completions` passed `tools` through without checking them. The chat route now applies the same rules, and the knob covers both routes.
  - A top-level key that folds to `tools` must be exactly `tools`.
  - `tools` must be an array of objects, and duplicate or case-folded keys inside an entry are refused.
  - Each entry's `type` must be exactly `function`, or start with an allow-listed prefix.
  - Any top-level key that folds to `web_search_options` is refused unless the prefix `web_search` is allow-listed.

Metric: `kubeclaw_gateway_requests_total{outcome="invalid_request"}`, which already exists.

Config: `KUBECLAW_GATEWAY_MESSAGES_SERVER_TOOLS` is a comma list parsed like `parse_models`, empty by default. It needs the five bookkeeping items in §2.1.

**D9 (G8): rate-limit refusal audit rows.**

Where the limiter applies:
- `refuse()` and the refusal write in `tool_exit` go through a gateway-owned `registration::Limiter` (60 s window, cap 10 000 keys).
- The key is `(code, via, principal, resource)`, with `resource` truncated to 120 characters. The unbounded parts go last, as `limiter_key` already does.
- A refusal for tool A therefore does not hide one for tool B.

What it writes and returns:
- The first row per key per window is written. Suppressed rows count in `kubeclaw_gateway_audit_suppressed_total{reason}`.
- If the write fails, the slot is released with `forget`, and the 500 fail-closed behaviour holds.
- A suppressed refusal still returns its own reason.

Never limited:
- The `Reason::code()` strings `invalid_token` (the bad-token refusal), `principal_disabled`, `token_revoked`, `wrong_kind`, `outside_run_scope`, `outside_key_scope` and `invalid_workload_token`. These are security-relevant. The exempt set is derived from the `Reason` variants, so a rename cannot drift. Amended in C11 task 2: the bad-token code is `invalid_token`, and the two key and workload codes were added.
- A holder of a valid token can trigger `bad_token` once per request, for example through a broken run row. That is accepted: the per-caller pools bound concurrency and the rows are needed for forensics.

Also outside the limiter, and documented as not covered:
- `policy.authorize` allow and deny rows (policy-owned);
- approval rows (`insert_approval_audit`);
- audit-mode notes.

Tests that count repeated refusals are updated:
- `a_tool_outside_allow_is_refused_before_quota_and_dial_with_one_deny_row_and_case_matters`
- `hook_names_and_unknown_tools_are_refused_and_the_callee_is_never_dialled`
- `a_registered_but_undeclared_target_is_not_declared_and_audited_while_unknown_stays_400`
- `depth_boundary_max_ok_plus_one_refused_and_audited`
- `audit_via_comes_only_from_the_verified_token_never_request_input`

**D10 (G11): add a withhold-only pass for keys and numbers.**
- String-leaf redaction stays as it is.
- After it, a second pass scans every object key at every depth, and every number in its `serde_json` decimal form, as `Shape::Plain`. Only that normalised form is scanned; the source text is not kept.
- Any hit in this pass withholds the whole result, whatever the rule's action, because a key or a number cannot be redacted in place.
- Keys and numbers count toward `MAX_NESTED_LEAVES` (4096) and share the scan budget. A result near the old string-only cap that has many keys may now exceed it and be withheld. This is accepted and called out in the CHANGELOG.
- Booleans and null are not scanned.
- The unit test `leaves_are_strings_at_any_depth_and_not_keys` is replaced.
- The docs (CHANGELOG, INSTALL "Tool output defences", author guide) are updated.

**D11 (G13): reserve in-flight cost against budgets.**

Reservations:
- `GatewayState` keeps in-memory reservations per budget scope: user, each group the user belongs to that has a budget, and the channel when the call carries one.
- The usage check adds the reservations of other in-flight calls to `spent`, and refuses when `spent + reserved >= limit`. A call's own estimate is never part of its own check, so a budget smaller than one call's worst case is not refused outright: the first call still runs. Once the check passes, the call adds its own estimate to the reservations. The refusal is the existing `UsageBudgetExceeded`, with `Retry-After` computed exactly as today (the end of the budget period).
- The group set comes from the same query the check already runs.
- Check and reserve are one atomic step:
  - First, `spent` is read from the database by the existing check.
  - Then, under a single in-memory lock, the reservations of other calls are summed for every scope and compared against each limit. If every scope passes, the call's own reservation is inserted in that same critical section. If any scope refuses, nothing is inserted.
  - A stale read of `spent` (a recorder that finished between the DB read and the lock, or one that finished after it) can over-refuse or under-count by at most one call's cost. This is accepted.
- The concurrency test fires N simultaneous calls at a budget that fits fewer than N worst cases, and asserts that only the allowed number are admitted.

Estimates, at the model's price:
- `/v1/messages`: `max_tokens` output tokens, plus `ceil(body bytes / 4)` input tokens.
- `/v1/chat/completions`: the larger of `max_completion_tokens` and `max_tokens` (whichever are present; both are cap-checked) output tokens, plus `ceil(body bytes / 4)` input tokens.
- `/v1/embeddings`: `ceil(body bytes / 4)` input tokens, with no output.
- An unpriced model reserves 0 cost (tokens are still reserved), the same as how unpriced usage is recorded.

Release:
- The reservation is released by the same guard that records usage: on success, error, drop or a D1 stream cut.

Behaviour change, documented in INSTALL and CHANGELOG:
- While other calls are in flight, a new call is refused if their worst-case estimates would use up the budget, even if their actual costs would have left room.
- A long stream holds its reservation until it ends.
- Overshoot is now bounded by one call's actual cost, not by the pool's concurrency.

Single replica only.

**D12 (G14): rate-limit service-mode calls.**

The counter:
- Service-mode calls that would be charged count in a fixed 60 s window per (`sub`, `via`), in memory. These are the LLM routes, embeddings, chat and `/mcp` `tools/call`.
- The knob is `KUBECLAW_GATEWAY_MAX_SERVICE_CALLS_PER_MINUTE`, default 3000 (50/s), minimum 1. The default is generous for batch embedding.
- The check is a new `Service` arm in `admit_target_charge`, in the turn and task arms' position, before quota.
- Each admitted call counts. A refused call does not.
- `tools/list` is uncharged and not counted, as D2 states.
- There is one window per (`sub`, `via`) across all call kinds, on purpose: a burst of tool calls can use up the window that the capability's embedding calls also need.

Refusal:
- Over the limit, the call is refused with a new `Reason::ServiceBudgetExceeded`: code `service_budget_exceeded`, HTTP 429, `Retry-After` set to the seconds left in the window.
- Rendering work in `error.rs`:
  - the `rate_limit_error` type;
  - the Retry-After branch;
  - the Anthropic, OpenAI and `/mcp` envelopes;
  - the numeric code index;
  - the `code()` string;
  - the message text; on `/mcp` the refusal is an HTTP 429, like `budget_exceeded`;
  - the error-rendering tests.

Config: five bookkeeping items, as for D8. The `svc:<capability>` quota buckets still apply. Single replica only.

### 2.1 Common bookkeeping

Each new knob needs five things:
- a `GatewayConfig` field and parse;
- tests for its default, its override and its rejection;
- its name in the `src/config.rs` known-variable list;
- rows in both INSTALL env tables;
- a CHANGELOG `[0.1.0]` line.

The new knobs are `KUBECLAW_GATEWAY_MESSAGES_SERVER_TOOLS` and `KUBECLAW_GATEWAY_MAX_SERVICE_CALLS_PER_MINUTE`.

Metrics:
- listing hit, miss and failed results (D2);
- `kubeclaw_gateway_audit_suppressed_total` (D9);
- the outcomes `turn_ended`, `task_ended`, `client_cancelled`, `deadline` and `timed_out` (D1, D5, D7);
- `service_budget_exceeded` (D12).

No migration is needed.

Docs:
- the author guide: D2, D5, D6, D7 (replacing "notifications/* (202)" with the cancel behaviour), D8, D10 and D12;
- INSTALL: D8, D10, D11 and D12;
- CHANGELOG `[0.1.0]`, with `[Unreleased]` staying `- None.`;
- PROJECT-STATE risk 500, rewritten to describe what remains (the single-replica limiters, the residual costs in D2, D9 and D11);
- the tool-exec hardening spec's "Not built" entry pointing here.

## 3. Not built
- Database-backed counters for D7, D11 and D12. They are single replica, like the other gateway limiters.
- Charging `tools/list`. Its residual per-callee registry read and authorize row are bounded, not removed.
- Rate-limiting `policy.authorize`, approval and note audit rows.
- Rewriting `/v1/messages` bodies.
- Per-delegation server-tool grants.

## 4. Testing

**Unit tests:**
- the cache sweep;
- id normalisation and the registry's seq-guarded removal;
- the limiter key;
- the `tools[]` key and type validator, covering every rejection case;
- the estimates;
- the service window;
- the key and number scan;
- the `ServiceBudgetExceeded` rendering in every envelope.

**Integration tests** (`crates/coordinator/tests/`):
- **D1:** a non-streaming call cut by the turn ending; a stream cut after data was sent, which ends with the error event and records the scanned usage; task mode.
- **D2:** cached `tools/list` makes no second dial within the TTL; the bounded concurrency; a stored manifest over the cap agrees between `tools/list` and `tools/call`.
- **D4:** a spent turn budget plus a pinned tool gives `budget_exceeded` with no dial; the same in task mode.
- **D5:** a slow guard (budget 30 s, which takes 25 s) with a short test deadline still dials; a guard that leaves less than 2 s gives `CODE_DEADLINE` after the charge, with no dial; a dial timeout gives `CODE_CALL_TIMED_OUT` after the charge.
- **D6:** the listing identity carries no channel or conversation, while the call identity does.
- **D7:** cancel by the same caller; cancels by another sub, via or depth that have no effect; a duplicate id; a cancel before registration and after completion; id type normalisation; the callee receives `notifications/cancelled`.
- **D8:** a `web_search_*` tool, a typed client tool, a duplicate `type`, a `TYPE` key, `MCP_SERVERS`, a non-string `type`, a non-array `tools`, and an allow-listed prefix. The upstream never sees a refused request.
- **D9:** repeated refusals write one row per key and count suppression; a different resource still writes; the never-limited codes always write.
- **D10:** a secret in a key withholds; a secret number withholds; string redaction is unchanged.
- **D11:** concurrent calls never overshoot (modelled on `concurrent_calls_never_overshoot_the_turn_budget`); a false refusal near the limit; the reservation is released on drop and on a stream cut.
- **D12:** the boundary at the limit, the window reset, `Retry-After`, per-(`sub`, `via`) isolation.

**e2e** (fixture-less, using `reference/fake-llm` in the cluster):
- Extend `e2e/tests/capability_composition.rs`, or add `e2e/tests/gateway_gaps.rs`, which posts to `{broker}/kubeclaw-gateway/v1/messages` with a capability token as `capability_composition.rs` does.
- **D8:** a `web_search_20250305` tool is refused with 400, and fake-llm recorded no call.
- **D1:** a turn calls `capability-echo`'s `chat` tool. That tool calls the gateway with the call's turn-mode delegation, and its message carries `DELAY_MS:20000`, so fake-llm sleeps before answering. The turn is cancelled during the delay. The nested call must end with `turn_ended` well before 20 s, and the turn ends cancelled. This covers the path before the upstream answers. The stream cut with its terminal error event is covered only by the integration test, because fake-llm cannot stall in the middle of a stream.

**Runs:**
- `cycle-tests` and lint per cycle.
- The new e2e and the affected files (`capability_composition`, `tool_approval`, `tool_output_rules`, `usage_budgets`, `llm_routing` where present) on kubeclaw-e2e-2.
- At the end, the full gate: the 192 non-fixture files on kubeclaw-e2e-2, plus the 10 host-fixture files on kubeclaw-e2e.

## 5. As built
- [x] C10 (branch `gaps/c10-lifecycle`). Built as specified, with these deviations:
  - **D5:** the guard stretch keeps the time the guards use, so guard time extends the deadline instead of consuming it. As a result, the 2 s floor only triggers when the deadline was nearly spent before the guards ran. Several slow guards run one after another can still exceed the single max-budget stretch. Any dial timeout, including the client's own 120 s timeout, now ends as `timed_out`. The deadline lives inside the existing `Stretch` task-local, not in a separate `Deadline` type.
  - **D7:** a cancel the caller requests uses its own exit code, `client_cancelled` (`CODE_CLIENT_CANCELLED`), so it is told apart from a cancel caused by the turn or task ending (`cancelled`). A cancel is noticed at the pre-charge check or after the charge, but not during the listing (step 7). A token with no turn or task id is never registered.
  - **D1:** a stream cut lands on an SSE event boundary. The tee holds a partial event back and drops it when the stream is cut. Cuts are counted in `kubeclaw_gateway_stream_cuts_total{route,outcome}`. In the e2e cluster, a nested chat call cut by a turn cancel is recorded as `client_closed`, because the capability's own request is dropped first. The `turn_ended` outcome itself is covered by the `gateway_pipeline` integration tests.
  - **Also fixed:**
    - A regression from C1: foreground Jobs had their own labels, so Kubernetes stopped copying the pod template's labels (`kubeclaw.io/tool`) onto them, which broke `kubectl -l kubeclaw.io/tool=…`. Job labels are now the template's labels plus `kubeclaw.io/source`. `e2e/gate/affected.map` now maps `jobs/*` to the fixture files that select Jobs by tool.
    - Two e2e assertions left stale by the API programme's fixed error texts.
    - A C8 e2e test (`a_guard_own_token_call_is_refused_guard_hops_required`) that failed on re-run, because it left `svc:echo` disabled.
  - **Fixture e2e on C10:** all 10 files pass (68 tests).
- [x] C11 (branch `gaps/c11-policy`). Built as specified, with these deviations and rulings:
  - **D8:** extended to `/v1/chat/completions` (the premise that chat checks its tools was wrong); see D8's amendment. Both routes share one scanner (`wire.rs` `check_tool_policy`). A scan parse error is a 400 invalid JSON (fail closed), and the first violation is kept but a real violation always replaces the soft `web_search_options` one, so key order cannot mask it.
  - **D9:** the never-limited set is derived from the `Reason` variants (`Reason::NEVER_AUDIT_LIMITED`), so it is the real codes (`invalid_token`, not `bad_token`) plus `outside_key_scope` and `invalid_workload_token`. `write_refusal_row` is the single write path for `refuse()` and `tool_exit`. Charge-phase refusals (`budget_exceeded`, `quota_exceeded`, `service_budget_exceeded`) write no audit row, so the limiter never sees them. Ruling (final fix wave): `tool_exit`'s post-charge exits (`deadline`, `timed_out`, `cancelled`, `client_cancelled`, `guard_refused`, ...) go through the limiter, one row per (code, via, principal, resource) per 60 s; the outcome metrics still count every exit; the key includes the tool name, so G8 is bounded, not closed. D8 400s write no audit row: they show only in `requests_total{outcome="invalid_request"}` and the logs. D11's chat estimate uses the larger of `max_tokens` and `max_completion_tokens` when both are present.
  - **D10:** a key or number hit counts in the hit metrics under the rule's own action (for example `redact`), although the result is withheld.
  - **D11:** an unpriced model reserves 0 cost but still reserves tokens. The stale read of spent can over- or under-count by one call. The reservation key is (subject kind, label). If the budget read fails, the call fails open with no reservation.
  - **D12:** the `/mcp` refusal is an HTTP 429 Anthropic envelope, consistent with `budget_exceeded`, not a 200 `isError`. The pinned-tool pre-check (D4) also checks the service window without consuming it. A call admitted by the window and then refused by quota stays counted.
  - **e2e (D8):** `gateway_gaps` posts a `web_search_20250305` tool as `svc:summarise` and sees 400 `invalid_request_error` with no new fake-llm `/v1/messages` call; a call without the tool succeeds (control), and so does a user-defined tool.
  - Not covered by integration tests: the service-window reset (unit tests only, no clock hook).
