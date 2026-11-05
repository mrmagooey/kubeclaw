# v2 typed tool failures: `OutboundEnd.tool_failures`

Status: approved (auto-develop; design coherence review passed in round 2 after revisions R1-R8, all folded in below).
Cycle 2 of the second scenario-gap programme (`docs/scenario-gaps.md`, gap 2). Date 2026-10-30. Drafted at `v2` @ `ab2faf76`;
implemented on `v2` @ `a1706946`, which includes gap 1 (`kubeclaw.on_tool_call`), so its refusals are classified here.

## 1. Problem

Scenario 9 asks that a user is notified when a tool or capability call fails. Today a failure reaches only the model:

- `CoordinatorMsg` has no failure information; the channel (and so the user) learns nothing unless the model chooses to
  say so.
- What the model sees is not safe to relay. A tool Job's raw `stderr_tail` is by design (kept). A capability error is
  `capability tool {name} failed: {e}` where `{e}` names the capability endpoint and upstream detail
  (`capability/mod.rs`, `CapabilityError` Display). A built-in error is `format!("{e}")`, raw sqlx text at times
  (PROJECT-STATE #142).
- An unreachable capability silently vanishes from the tool list (`turn/tools.rs` breaker `continue`, listing error,
  listing budget); the model cannot say "the mail service is down", only "I can't do that".
- One `JobRunner` `Err` aborts the batch: `persist_synthetic_error_results` then `return Err(e)`, and the whole turn ends
  with the generic `turn_error`, losing every other result.
- A background task that failed or timed out after the turn ended reaches the user only as model prose.

## 2. Goals and non-goals

Goals:
- A closed, typed vocabulary of 13 failure codes with one fixed English message each, never carrying tool, capability or
  model text.
- `ToolFailure{tool, code, message}` entries on `OutboundEnd.tool_failures`, behind `Features.tool_events`, on every
  End path (completed, failed, cancelled, timed out), durable under `acks`.
- Platform internals removed from model-visible text (capability errors, built-in internal errors).
- A `JobRunner` `Err` becomes a per-call error result; the batch and the turn continue.
- A fixed system-prompt health note when a granted capability is omitted for health.
- A task follow-up End reports a failed or timed-out background task.
- Reference vehicle (`reference/channel-http`), conformance check, docs, tests at all three levels.

Non-goals:
- A live per-tool frame (`ToolEvent` on `CoordinatorMsg`). See D1 and section 4.9 for the recorded deviation.
- Reporting successful calls (D2).
- Hiding tool stderr or a capability's own `isError` text from the model (R5, section 4.10).
- Image-pull / unschedulable fast-fail: those still surface as `tool_timed_out` (D12).
- Stable End-level error codes for quota and attachment `turn_error` Ends (#279, D13).
- Other reference adapters (they never declare `tool_events`).

## 3. Decisions

| # | Decision | Why |
|---|---|---|
| D1 | Carrier is `repeated ToolFailure tool_failures = 8` on `OutboundEnd`; no new `CoordinatorMsg` variant. | The End is the one durable frame (acks/outbox store `end.encode_to_vec()`, replay re-applies features), reaches every turn including errored and guard-covered ones, and adds no oneof variant (four reference adapters match exhaustively). A live frame is lost to a disconnected adapter, the opposite of "the user is notified". |
| D2 | Failures only; no `ok` events. | The scenario is failure notification; ok events add noise and a disclosure surface. |
| D3 | Gate `Features.tool_events = 10`; entries are stripped for sessions that did not declare it, at send and at replay. | Additive; undeclared adapters see no change. |
| D4 | Entry `ToolFailure{tool=1, code=2, message=3}`; `tool` is the model-visible tool name, `code` from the closed set, `message` the fixed text for the code. | `turn_id` is already on the End; `status` is subsumed by `code`. |
| D5 | Closed vocabulary of 13 codes (section 4.2); adapters render an unknown code by its `message`. | Codes a UI can act on; fixed text keeps third-party prose out of the user surface; later codes are additive. |
| D6 | Model text: remove platform internals only. Capability `Err` becomes `capability tool {name} failed: {code}`; built-in internal errors become `built-in tool {name} failed: internal error`; tool stderr unchanged. | Stderr is the tool author's channel to the model (tool-author-guide) and helps recovery. |
| D7 | `ToolError::user_facing(msg)` marker error for built-ins, detected by downcast at the built-in `Err` arm; everything else is opaque. Trait signature unchanged. | Minimal change to the 8 built-in impls (#142). |
| D8 | A `JobRunner` `Err` becomes a per-call `isError` result `the tool could not be run`, code `tool_unavailable`; batch and turn continue. A DB failure persisting a real result stays turn-ending. | One broken pod must not lose the answer; matches identity/delegation/credential failures, which are already per-call. |
| D9 | Health note: for each granted capability omitted for health, one fixed `injected_context` entry. No `ToolFailure` (no call happened). | The model can say "the mail service is down"; computed after authorization, so nothing about ungranted capabilities is disclosed. |
| D10 | A task follow-up End carries a `ToolFailure` for a failed or timed-out task. The status is passed into the turn on `TaskInjection`. | Covers failures after the turn ended; delivery already distinguishes statuses. |
| D11 | `on_tool_call` (gap 1) deny, closed failure or ambiguous rewrite is `not_permitted`; an `on_tool_result` withhold/replace leaves the classification of the underlying outcome unchanged. | Consistent; no content leaks into the typed field. |
| D12 | Image-pull / unschedulable fast-fail deferred. | Separate k8s behaviour change; `tool_timed_out` is truthful to the user today. |
| D13 | `turn_error` End codes (#279) are out of scope. | Interacts with the deliberate non-disclosure at `identity_*`. |
| D14 | `reference/channel-http` declares `tool_events` and exposes `tool_failures` in its client API; the conformance kit gains an advisory check. | Vehicle pattern; other reference adapters never declare it. |
| D15 | The per-turn failure log lives in the turn `trail`, capped at 32 entries; overflow ends with the sentinel `more_failures`. | The trail survives a dropped turn body, so cancelled and timed-out Ends carry what happened so far (R1, R3). |
| D16 | `send_end_coded` keeps its signature; a new defaulted method carries failures (section 4.4). | Three production callers and about five test fakes stay untouched. |

## 4. The interface

### 4.1 Proto (`crates/proto/proto/kubeclaw/channel/v1/channel.proto`)

Field numbers verified free at `ab2faf76` and again at `a1706946`: `OutboundEnd` uses 1-7 (next is **8**), `Features` uses 1-9 (next is **10**);
neither message has a `reserved` range. Nothing was renumbered.

```proto
// One tool or capability call that failed during the turn. Present only for an adapter that declared
// `Features.tool_events`. `code` is from a closed set the coordinator may extend: render an unknown code by `message`.
// `message` is a fixed English text chosen by `code`: it never carries tool, capability, user or model text.
message ToolFailure {
  string tool = 1;     // the model-visible tool name; empty on the `more_failures` sentinel
  string code = 2;     // ^[a-z_]+$
  string message = 3;
}
// OutboundEnd:
repeated ToolFailure tool_failures = 8;   // at most 32; additive, ignorable
// Features:
bool tool_events = 10;                    // echoed in Registered.effective_features
```

`Features.tool_events` follows the `presence`/`acks` pattern: declared in `Register.features`, echoed in
`Registered.effective_features` by `build_registered`, stored per session (`features_for`). Prost struct literals of
`OutboundEnd` or `Features` without `..Default::default()` (e.g. `reference/channel-http/src/main.rs` `Features {..}`) stop
compiling and take `..Default::default()` or the new field; the compiler finds them all.

### 4.2 Code vocabulary

Closed set, each matching `^[a-z_]+$`. The messages are pinned by a unit test.

| code | message |
|---|---|
| `tool_error` | `the tool reported an error` |
| `tool_timed_out` | `the tool did not finish in time` |
| `tool_resource_limit` | `the tool was stopped for exceeding a resource limit` |
| `tool_unavailable` | `the tool could not be run` |
| `capability_unavailable` | `a service this tool depends on is not reachable` |
| `capability_error` | `a service this tool depends on reported an error` |
| `not_permitted` | `this tool call is not permitted` |
| `approval_declined` | `this tool call was not approved` |
| `quota_exceeded` | `a usage limit was reached for this tool` |
| `credential_required` | `a credential is needed for this tool` |
| `invalid_call` | `the tool call was not valid` |
| `internal_error` | `the tool call failed unexpectedly` |
| `more_failures` | `further tool calls failed` |

(Spec decision: the exact English of every message except `credential_required`, `not_permitted` and `more_failures`
is chosen here; the design fixes only those three and the rule that no message names a secret, service, policy or
capability. Why: a plan writer needs concrete strings to pin.)

### 4.3 Classification rules

Where each code is produced. The code is computed where the outcome is built and carried in the outcome types
(`ToolCallOutcome::Refused` and `Dispatched` gain `failure: Option<FailureCode>`); it is never inferred from the model-
visible text afterwards. (Spec decision: why: text can be rewritten by a result guard and by the model-facing changes
below, and D11 requires the classification to survive them.) A table-driven unit test pins every row.

| Path | Code |
|---|---|
| Registry/Job tool `JobResult::Error` (non-zero exit, exit-0 invalid output); registry tool result `isError` from valid JSON output | `tool_error` |
| `JobResult::Error` whose tail starts `killed: OOMKilled` or `killed: evicted` | `tool_resource_limit` |
| `JobResult::Timeout`; a task row `TimedOut` | `tool_timed_out` |
| `JobRunner` `Err` (D8); `workspace_failed` (`the tool's workspace could not be prepared`); `tool_job_failed` (`the tool could not be run`); pod lost; output too large; invalid UTF-8; `DisabledJobRunner` (`tool execution is disabled: ...`); workspace-capacity message | `tool_unavailable` |
| Capability transport `Err` of class `ConnectRefused`, `Dns`, `Tls`, `Connection`, `Timeout`, `Http5xx` | `capability_unavailable` |
| Capability `Err` of class `Http4xx`, `McpError`, `InvalidResponse`, `Unclassified`; a capability tool result with `isError` | `capability_error` |
| Built-in `Err` carrying the `ToolError::user_facing` marker | `tool_error` |
| Built-in `Err` without the marker; identity or delegation mint failure; `no identity keyring configured`; anything unclassified | `internal_error` |
| Policy re-authorization refusal; credential D0 deny (registry and capability); `on_tool_call` deny, closed failure or ambiguous rewrite (`call_denied`, `call_guard_failed`, `call_ambiguous`); egress-profile image mismatch | `not_permitted` |
| `ResolveError` (key needed, awaiting approval, not available, needs DM); capability `user credentials unavailable for this turn`; broker `secret_missing` / `binding_mismatch` hint | `credential_required` |
| Approval declined / expired / no_user / repeat_declined | `approval_declined` |
| `tool_invocation` quota exceeded; anonymous denied | `quota_exceeded` |
| Argument schema refusal; unknown tool; task-result marker misuse | `invalid_call` |
| Overflow sentinel (section 4.5) | `more_failures` |
| `on_tool_result` withhold or replace | the classification of the underlying outcome, unchanged |

(Spec decision for the rows the design did not list: workspace-capacity message, capability `user credentials
unavailable`, `no identity keyring configured`. Why: placed by the design's own principle: could-not-be-run is
`tool_unavailable`, a missing user key is `credential_required`, platform wiring is `internal_error`.)

Job-failure rows match the fixed texts through named constants exported by the jobs layer (`OOM_KILLED_REASON` prefix,
the eviction prefix, `TOOL_COULD_NOT_BE_RUN`, `TOOL_POD_LOST`, `TOOL_OUTPUT_TOO_LARGE`, `TOOL_EXECUTION_DISABLED`, the
workspace text), not literals; a drift test builds each text through its producer (`interpret_completion`,
`pod_evicted`, `workspace_failed`, `tool_job_failed`) and asserts `from_job_result` classifies it. A tool author can
print one of these texts on stderr and so choose between `tool_error`, `tool_resource_limit` and `tool_unavailable`
for their own tool; accepted (section 8).

`ErrorClass` and `classify()` (`capability/mod.rs`) are the source for the two capability rows; they already exist and
are used by health only.

### 4.4 Where failures are recorded and sent

The failure log is a `Mutex<Vec<ToolFailure>>` on `TurnTrail` (`turn/mod.rs`), beside `rows`, `presence` and `metrics`,
so it outlives a dropped body. `call_and_guard_tool` appends one entry for every non-ok outcome (refused, dispatched
with a code, per-call `JobRunner` error). `OutboundRich` gains `tool_failures: Vec<ToolFailure>`.

Every End path carries the log:

- `Ending::Finished(Ok(out))`: `run_turn_inner` sends `OutboundRich { tool_failures: trail.failures(), ..out.rich }`.
  Because the log is attached here and not inside `TurnOutput`, a covered turn's `Replaced` and `Withheld` verdicts
  (`finish_covered_turn` drops the staged rich content) keep the failures: they are platform classification, not
  hook-judged content.
- `Ending::Finished(Err(e))` (the `turn_error` End): passes `OutboundRich { tool_failures: trail.failures(),
  ..Default::default() }`, not `default()`. `RegistryOutboundSink::shape_end` today discards all rich content when
  `error` is set; it keeps `tool_failures` and still discards attachments and links.
- `Ending::Interrupted` (cancelled, turn timeout): `end_interrupted` (`turn/mod.rs`, today `send_end_coded`) calls the
  new method below with `trail.failures()`.
- Task follow-up turns (`run_followup_turn`) use the same paths, plus the entry of section 4.8.

`OutboundSink::send_end_coded` keeps its signature. A new method is added with a default implementation:

```rust
async fn send_end_coded_with_failures(&self, turn_id: &str, code: &str, message: &str,
    tool_failures: Vec<ToolFailure>) -> anyhow::Result<RouteOutcome> {
    let _ = tool_failures;
    self.send_end_coded(turn_id, code, message).await
}
```

`RegistryOutboundSink` overrides it (builds the coded End with the failures) and reimplements `send_end_coded` as a call
to it with an empty vec. Only `end_interrupted` calls the new method. Why this and not a new argument: `send_end_coded`
has three production callers (`channel/mod.rs` `end_coded` ~1452, `task/delivery.rs` `send_notice` ~292,
`turn/mod.rs` `end_interrupted` ~2902) and five test fakes (`tests/common/mod.rs`, `hook_extensions_turn.rs`,
`tool_approval_turn.rs`, plus the forwarding wrappers in `presence.rs` and `turn_control.rs`); two of the callers have no
turn and no failures, and a default impl keeps every fake compiling. The recording sink in `tests/common/mod.rs`
overrides the new method so tests can assert on the failures; the two forwarding wrappers forward it too.

### 4.5 Limits and sanitising

- At most 32 entries per End. When more than 31 failures were recorded, entry 32 is
  `{tool: "", code: "more_failures", message: "further tool calls failed"}` and later failures are dropped. A turn has at
  most `MAX_TURN_ITERATIONS` rounds, so the log is bounded in memory.
- `message` is always the fixed text of the code; no input reaches it. `code` is always from the set.
- `tool` is the model-visible name, already restricted by manifest and capability tool-name validation; the coordinator
  additionally truncates it to 128 characters (spec decision: why: a defensive bound on a third-party-supplied name on
  a typed field; names never legitimately approach it).
- Failures for a repeated tool are not deduplicated: one entry per failed call, in call order.

### 4.6 Wire behaviour

| Session | `OutboundEnd` |
|---|---|
| Declared `Features.tool_events` | Carries `tool_failures` (possibly empty) on every End kind, incl. coded Ends (`turn_cancelled`, `turn_timed_out`) and `turn_error`. |
| Did not declare it | `tool_failures` is empty on the wire. `apply_features` (`channel/sink.rs`) clears it, as it clears links; `channel/registry.rs` re-applies `apply_features` on replay per destination session. Behaviour is byte-identical to today. |

Under `acks` the End is stored with the field intact and gated per session at replay, so a failure notice survives an
adapter restart. Presence and other live frames are unchanged. A coordinator older than this field sends none; an older
adapter ignores unknown fields.

### 4.7 Model-facing text

Changes (all other tool text is unchanged, stderr included):

| Case | Before | After |
|---|---|---|
| Capability call `Err(e)` | `capability tool {name} failed: {e}` | `capability tool {name} failed: {code}` where `{code}` is `ErrorClass::code(status)` (`connect_refused`, `dns`, `timeout`, `tls`, `connection`, `http_503`, `http_error`, `invalid_response`, `mcp_error`, `error`); the full error stays in the `warn!` log. When the capability answered with a JSON-RPC error (`McpError`, or `Http4xx` carrying one), its own `error.message` is kept: `capability tool {name} failed: {code}: {message}` (amended at plan time: the message is capability-authored text for the model, as `isError` text is under 4.10, and `capability/mcp.rs` already keeps it deliberately; only endpoint and transport detail are removed) |
| Built-in `Err` marked user-facing | raw text | the marked text, unchanged |
| Built-in `Err` unmarked | raw text (sqlx etc.) | `built-in tool {name} failed: internal error` (full error already `warn!`ed) |
| `JobRunner` `Err` | batch aborted, turn `turn_error` | per-call result `the tool could not be run`, `isError` |

`ToolError` lives in `turn/tools.rs` beside `BuiltinTool` (spec decision: why: it is the built-in trait's contract and
the dispatch arm that downcasts it is in `turn/mod.rs`): a `std::error::Error` struct wrapping the message, built by
`ToolError::user_facing(msg)` and returned as `anyhow::Error`. The built-in `Err` arm in `dispatch_tool_call` uses
`downcast_ref::<ToolError>()`. The impls to mark are those in `turn/read_message.rs`, `turn/attachment_tools.rs`,
`task/tools.rs`, `schedule/mod.rs`, `schedule/lifecycle.rs`, `secrets/user_services.rs`, `identity_link.rs` (messages
meant for the model: `no such schedule in this conversation`, argument and permission messages); `turn/metrics.rs` is a
test fixture. This closes PROJECT-STATE #142.

A mid-batch `JobRunner` `Err` (the `deps.jobs.run_with_services(..)` call in the registry arm of `dispatch_tool_call`)
is logged at `error` as today and converted there to the per-call result; `persist_synthetic_error_results` is no
longer reached for it. The other `?` abort sites (a DB error loading state, persisting the real result) stay
turn-ending and still use the synthetic-result path. The pre-Job bail sites in `jobs/k8s.rs` (gateway base-URL fold,
egress mismatch, reserved/duplicate env, keyring mint, credential ids, `build_job_spec`) return `Err` and so also become
per-call `tool_unavailable` results via the same arm. A wedged runner can fail every call in a turn; that is bounded by
the existing iteration and turn-time limits and accepted (R7).

### 4.8 Task follow-up status (D10)

`TaskInjection` (`turn/mod.rs`) gains `failure: Option<FailureCode>`, set by `build_injection` (`task/delivery.rs`) from
the row: `TimedOut` gives `tool_timed_out`; `Failed` gives `tool_error` for a `source == "job"` row and
`capability_error` for a capability row; `Completed` gives none. After `inject_result` returns `Injected` in
`run_turn_body`, the turn appends `ToolFailure{tool: inj.tool, code, message}` to the trail log, so it rides the
follow-up's End by section 4.4 and so the follow-up can report it to the user even if the model's prose does not. A
follow-up only runs with a live session; a deferred or given-up delivery yields no `ToolFailure`, and the existing
`task_undeliverable` End is unchanged.

### 4.9 Documented deviation from the gap's wording

The gap proposed a live `CoordinatorMsg` frame `ToolEvent{turn_id, tool, status, code, safe_message}`. This design
departs from it deliberately and the docs say so (guide, `docs/scenario-gaps.md` gap 2, this spec):

- The carrier is `ToolFailure{tool, code, message}` on `OutboundEnd`, not a live per-tool frame. Streaming adapters learn
  of failures at turn end, not as they happen. A live frame remains possible later work.
- `turn_id` is the End's; `status` is subsumed by `code`; `safe_message` is `message`.
- The gap's phrase "raw `stderr_tail` included" is only partly addressed: **no stderr is removed from the model's view**
  (it is the tool author's channel to the model). The safety claim covers the typed field only.

### 4.10 Safety scope

`tool_failures` is safe to show a user: fixed text, closed codes, a validated tool name. The model still sees tool stderr
and a capability's own `isError` result text (both authored by the tool or capability for the model) and may relay
them in prose; the mitigation is an `on_tool_result` guard (existing), documented as such. Platform internals (endpoint
URLs, transport errors, sqlx text) are no longer model-visible.

### 4.11 Health note (D9)

`visible_tool_list` keeps its signature and `Vec<VisibleTool>` return (nine test call sites). A new
`visible_tool_list_with_health` returns `VisibleTools { tools, unavailable: Vec<String> }`; `visible_tool_list` is a
wrapper returning `.tools`; `run_turn_body` calls the new function. (Spec decision: why: avoids changing nine test call
sites for a field only the turn reads.) `visible_capability_tools` collects, in the order they occur and only after
the principal's grant decision (the existing `continue` points are after authorization):

- a capability skipped because `health.is_unreachable(&row.name)`;
- a capability whose listing returned `Err` ("capability unreachable while listing tools");
- every capability in `to_list` when the whole-phase `CAPABILITY_LISTING_BUDGET` (10 s) is exceeded.

An identity-mint skip is not included (a platform fault, not health). The turn appends one entry per name, sorted and
deduplicated, one per line, to the turn's system prompt (after any operator prompt, separated by a blank line; with no operator
prompt the system prompt is just the note lines), exactly:

`capability <name> is currently unavailable; its tools are not offered in this turn`

where `<name>` is the registered capability name. The note is per turn and never persisted. It rides the system prompt and not `injected_context` because injected context
is spliced as user-role messages after the newest message, which made the note the model's last input: in a task follow-up
turn it came after the `kubeclaw/task_result` tool_result, and a model answered the note instead of the user (spec decision:
why: the note is a fact about which tools exist this turn, and must never displace the user's message or the tool result as
the newest input). With no unavailable capability the system prompt is byte-for-byte unchanged. A capability the principal is not granted produces no note. No `ToolFailure` is recorded.

Amended at plan time: the note covers only a capability the principal holds in full (`ListMode::Full`). A capability
listed per tool (some tools granted, or the grant is under a channel ceiling) gets no note, so a note never names a
capability whose tools the principal cannot use.

Amended after the e2e gate: the note was first appended to `injected_context` after the hook contributions; five
`background_jobs` e2e tests showed the placement made it the newest message, so it moved to the system prompt (above).

### 4.12 Covered turns

On a turn covered by `on_turn_reply`, `ReplyVerdict::Replaced` and `Withheld` keep `tool_failures` (section 4.4); only
attachments and consulted links are dropped. `Pass` keeps everything. The user therefore sees both the guard-chosen text
and the platform's classification of what failed.

## 5. Reference vehicle and conformance

`reference/channel-http` (a vehicle; production adapters are third party):
- `Config.declare_tool_events` from `KUBECLAW_CHANNEL_DECLARE_TOOL_EVENTS`; default off, only the exact value `true`
  declares it (spec decision: why: matches `declare_presence`, so existing e2e adapters are unchanged).
- It sets `Features.tool_events` in `Register` and, when declared, carries the End's `tool_failures` through
  `TurnEvent::Done` into the SSE `done` payload (`render_done`) as `"tool_failures": [{"tool","code","message"}]`,
  absent when empty. Codes and messages are passed through verbatim with no mapping, which is the rule the guide states:
  an unknown code renders by its `message`. When not declared, it ignores any entries (defence in depth, as for links).
- Unsolicited/inbox Ends do not render failures (spec decision: why: vehicle only; the e2e drives a request turn).

Conformance (`conformance/channel`): when `register.features.tool_events` is declared, the fake coordinator's reply End
(built by `rich_extras_for`) also carries two entries, one with the known code `tool_error` and one with an unknown
code `future_code` and a message, and a new advisory `tool_events_feature_honoured` is decided like the other feature
checks (the reply could still be delivered and acknowledged). It is reported as a warning, never fails an adapter, and
is absent when the feature is not declared. The guide's check table gains the row.

## 6. Docs to update

- `docs/channel-adapter-guide.md`: section 2 Features table (`tool_events`); section 3 End fields; a new
  "Tool failures" section after section 6 (fields, the 13-code table with messages, the normative rule "render an unknown
  code by its `message`", the durability and replay behaviour, the deviation of 4.9); section 9 check table
  (`tool_events_feature_honoured`); section 10 error-code note (the set is still open; `turn_error` is unchanged);
  section 11 (a task follow-up End can carry a failure); section 18 (channel-http vehicle).
- `docs/tool-author-guide.md`: stderr behaviour unchanged and still model-visible; the per-call runner error; failure
  codes a tool's exit maps to (non-zero exit, timeout, OOM/evicted wording at the existing `tool exited ...` lines).
- `docs/capability-author-guide.md`: unreachable capability behaviour (tools disappear, the model gets the health note,
  no `ToolFailure`), the new `capability tool X failed: <code>` text and the code-to-`capability_*` mapping.
- `docs/INSTALL.md` "Capability health and the circuit breaker (G6c)": the health note.
- `docs/specs/2026-10-08-v2-capability-health.md`: pointer amending the silent-drop and `failed: {e}` statements.
- `docs/PROJECT-STATE.md`: #142 closed; #279 note that `turn_error` codes remain out of scope.
- `docs/scenario-gaps.md` gap 2 marked delivered, with the deviation of 4.9; `CHANGELOG.md` `[0.1.0]`.

## 7. Testing

- **Unit:**
  - `FailureCode` strings and messages pinned; each matches `^[a-z_]+$`; the set has 13 members.
  - Table-driven classification of every row of 4.3: each `JobResult` shape, each `ErrorClass` (incl. `Http5xx` vs
    `Http4xx`), each refusal kind, each `ResolveError`, approval refusals, quota, schema refusal, unknown tool; the
    job-failure drift test of 4.3 against the real producers.
  - `ToolError::user_facing` downcast; a test enumerating every built-in's known user-facing messages and asserting each
    is marked and model-visible, and a forced internal error (e.g. a sqlx error) is opaque and logged (R6).
  - The failure log cap: 31 entries then the `more_failures` sentinel, no further growth.
  - `apply_features`: `tool_failures` cleared without `tool_events`, kept with it; `shape_end` keeps `tool_failures` on an
    error End and still drops attachments and links; `send_end_coded_with_failures` default impl delegates; the
    registry sink override carries failures; `send_end_coded` unchanged on the wire.
  - `visible_tool_list_with_health` collects names only after authorization (ungranted capability not collected);
    the note text is exact and sorted.
  - Proto round-trip of `ToolFailure` and field numbers 8 and 10 (`crates/proto/tests/channel_roundtrip.rs`);
    `Features.tool_events` echoed in `build_registered`.
  - `build_injection` sets `failure` per status and source.
  - channel-http: `render_done` includes `tool_failures` when declared and omits them when empty or undeclared; **a test
    with an unknown code (`future_code`) asserts the code and message are passed through verbatim.**
- **Integration (coordinator, in-process fakes and Postgres fixture):**
  - A turn with a failing registry tool (non-zero exit), a capability `ConnectRefused`, a capability `Http4xx`, a policy
    refusal and an unknown tool: the End has the five entries with the right codes in call order.
  - A `FakeJobRunner` `Err` mid-batch: both tool results are persisted (the failed call as `the tool could not be run`,
    the other real), the turn ends successfully, the End carries `tool_unavailable`. `tests/context_window.rs` (~937,
    ~910), which pins the old abort and `TURN_ERROR_MESSAGE`, is rewritten to this contract.
  - Capability error text sent to the model is `capability tool X failed: <code>` and contains no endpoint (assert on
    the persisted tool result); built-in internal error is opaque, a user-facing one is kept.
  - A session without `tool_events` receives an End with no entries for the same turns; a declaring session does.
  - `Finished(Err)` (e.g. a failing DB persist after one failed tool call) carries the trail's failures, not none.
  - An interrupted turn (cancel, and turn timeout) after a failed call carries the failures on its coded End.
  - **Covered turn:** a turn covered by `on_turn_reply` with a failed tool call, once with a `Replaced` and once with a
    `Withheld` verdict: the End has the replacement text, no attachments or links, and still the failure.
  - Durable replay: an `acks` End stored with failures is replayed with entries to a declaring session and without to a
    non-declaring one.
  - Health note: present in the prompt for a granted capability whose breaker is unreachable, for a listing error and for
    a listing-budget overrun; absent for an ungranted capability; not persisted (absent from the next turn's history);
    no `ToolFailure` recorded.
  - Task follow-up: a Failed job task, a TimedOut job task and a Failed capability task each yield an End with the entry
    (`tool_error`, `tool_timed_out`, `capability_error`); a Completed task yields none.
  - Overflow: 33 failing calls in a turn (iteration bound permitting, via repeated rounds) yield 32 entries ending in
    `more_failures`.
- **End-to-end (`e2e/tests`):** a new `typed_tool_failures.rs`, driven by fake-llm `CALL_TOOL` through a real turn with
  the channel-http vehicle declaring `tool_events`: a registry tool that exits non-zero and a call to an unreachable
  capability produce `tool_failures` in the SSE `done` payload with the fixed codes and messages, the answer text still
  arrives, and a vehicle that does not declare it sees none. A second case kills a runner call (job runner error) and
  asserts the turn still completes. The model-facing text is asserted from the stored tool result: no endpoint in the
  capability error. `capability_conformance` covers the new advisory. `docs_typed_tool_failures.rs` pins the docs (the
  code table, the unknown-code rule, the deviation paragraph, the no-stderr statement). New files are mapped in
  `e2e/gate/affected.map` (including a rule for the new vehicle env var if the manifests change); existing e2e files
  that pin changed text (`guard_hooks` `capability tool mail__peek failed`, `capability.rs`, `turn.rs`) are updated.

## 8. Accepted limits and follow-ups

- Streaming adapters learn of failures at turn end, not live; a live frame stays possible later work.
- The model can still relay tool stderr or a capability's own `isError` text in prose; mitigate with an
  `on_tool_result` guard.
- A tool author who prints one of the platform's fixed failure texts on stderr can choose among `tool_error`,
  `tool_resource_limit` and `tool_unavailable` for their own tool. The effect is the label only.
- A wedged runner can fail every call of a turn individually, bounded by the iteration and turn-time limits.
- A `Completed` task whose result is `isError` produces no failure entry; the model sees the error text.
- Image-pull and unschedulable failures still surface as `tool_timed_out` (D12); k8s fast-fail is a follow-up.
- `turn_error` Ends keep the single generic code; stable End codes for quota and attachment failures (#279) remain
  open (D13).
- A failure during a delivery that is deferred or given up is not reported (the existing `task_undeliverable` End
  stands).
- Other reference adapters (irc, web, matrix, device, webhook) do not declare `tool_events`.
