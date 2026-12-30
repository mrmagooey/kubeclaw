# v2 tool result ids, the round-trip limit End, and four porting notes

Status: approved design, not built. Date 2026-12-30. Base: `main`. Paths are relative to the repository root. Three small changes: (a) the `kubeclaw.on_tool_result` arguments carry `capability` and `raw_tool` for every capability tool result, not only for a nested `/mcp` result, so a guard can join the call and the result phases; (b) a conversation turn stopped by the round-trip limit ends with its own error code `turn_round_trip_limit` and a fixed message that says the turn stopped at the limit and names the background tasks it started that are still running; (c) INSTALL and the capability author guide gain four notes for an author porting an engine onto the platform. It adds no migration, no environment variable, no metric, no RBAC rule, no network rule, no chart value, no route and no admin error code; it adds one wire error code, two hook argument members on more paths, one store read and two accepted risks (verify next free numbers at rebase: provisionally 615 and 616). There are no current deployments, so no stop release and no rollout handling are designed.

## 1. Context and request

An author porting an engine onto the platform reported four things that this spec accepts.

1. Their guard counted `on_tool_result` deliveries by capability and found none for its own tools. A read of the code found no path on which a dispatched capability result skips the hook (the native loop, agent runs and capability-started background runs all reach `finish_call` and `run_tool_result_hooks`; refusals before dispatch are not guarded by design). What the read did find: on the native path the result arguments carry only the model-visible `tool` and `source`, while the call arguments carry `capability` and `raw_tool`. A tally keyed on `capability` sees calls and no results. Accepted: give results the same two members, and add a regression test for the declaring capability's own tool inside a run it started.
2. A turn that hit the round-trip limit told the user "an internal error occurred while processing this turn", although nothing was broken and a background task it had started was still running. Accepted: its own code and a fixed message that says what happened and names the task.
3. Four lessons from the port belong in the docs: the two gates on a `cidr` target, host versus `cidr` targets for pods that bypass the broker, redaction in place, and the API server's real port and DNS settings for a capability's own chart.

Acceptance: (1) a capability tool result's guard arguments name the capability and the tool as it lists it, on every native path, and a task-delivered result of a capability task names them when the row recorded its tool; (2) the declaring capability's own tool, called inside a background run it started, reaches its `own_runs` result guard (test); (3) a turn stopped at the limit ends `turn_round_trip_limit` with the fixed text and the ids of its still-running tasks; (4) the four notes are in INSTALL and the guide, each checked against the code.

## 2. Facts the design rests on (verified in the tree)

- **Result arguments.** `crates/coordinator/src/turn/hooks.rs` `tool_result_args(call: &ToolResultCall, kind, started_via)` builds `{tool, source, is_error, turn_kind[, agent_started_via]}`. `ToolResultCall` has `tool`, `source`, `tool_use_id`, `result`, `max_response_bytes`. Built at two sites: `turn/mod.rs` `finish_call` (every dispatched call of a turn, of an agent run and of `POST /v1/tool-calls`, which all go through `execute_call` and `finish_call`) with `source` mapped from `ToolSource` (`Capability { capability, raw_tool_name }` gives `ToolResultSource::Capability`), and `turn/body.rs` task delivery (`ToolResultSource::Task`, `tool` = the task row's `capability` column, skipped for `core_text`).
- **Call arguments.** `tool_call_args_for` adds `capability` and `raw_tool` exactly when `source` is `capability` (a `debug_assert` pins both-or-neither). The `on_tool_call` schema requires them for `source: "capability"` and forbids them otherwise.
- **Nested results.** `tool_result_args_for(GatewayResult)` (the `/mcp` result phase) already sends `capability` and `raw_tool` (the callee), plus `calling_capability`, `task_id`, `target_scope`. The result schema `crates/proto/schemas/hook-on-tool-result-args.schema.json` allows `calling_capability`, `capability`, `raw_tool`, `task_id`, `target_scope` and `structured_content` only with `turn_kind: "gateway"` (an `allOf` `if/else`), with `capability` and `raw_tool` both-or-neither.
- **SDK.** `crates/capability-sdk/src/hooks.rs` `OnToolResultArgs` already has `capability: Option<String>` and `raw_tool: Option<String>`; only their doc comments say "turn kind `gateway` only".
- **Conformance.** `conformance/capability/src/hook_sample.rs` `sample_tool_result_arguments()` sends `source: "capability"` without the two members; `the_tool_result_sample_matches_its_args_schema` validates it against the schema. The guide's C17 row quotes that sample.
- **Task rows.** `crates/coordinator/src/task/delivery.rs` `build_injection` and `build_group_injection` build `TaskInjection` (the only two constructors). `TaskRow.source` is `capability`, `job` or `agent`; `TaskRow.origin_tool` is the capability's raw tool name for a capability row (null when the name was not safe to store) and unused for the others. `store_result::rule_tool_of` already reads it the same way.
- **The limit.** `turn/body.rs` loops `for iteration in first_iteration..MAX_TURN_ITERATIONS` (`MAX_TURN_ITERATIONS = 25`, `turn/mod.rs`) and then `anyhow::bail!("turn exceeded the maximum of {MAX_TURN_ITERATIONS} LLM/tool round trips without completing")`. A resumed turn starts at `first_iteration` = its stored assistant rows, so a resume that is already at 25 reaches the same bail without a model call. The loop serves inbound, scheduled and task follow-up turns; agent runs have their own loop.
- **How a turn error reaches the channel.** `conclude_turn` → `send_ending`: `Ending::Finished(Err(e))` logs `run_turn_body failed` at `error` and calls `send_end(turn_id, "", Some(wire_error_text(&e)), rich with trail.failures())`, which always renders the code `turn_error` (`channel/sink.rs`). Coded Ends (`turn_cancelled`, `turn_timed_out`, `lease_lost`) use `send_end_coded_with_failures(turn_id, code, message, failures)`, which renders the same frame with its own code; the default trait method falls back to `send_end_coded` and then to `send_end`, so every other sink keeps working. The stored turn row ends `failed` (`EndReason::Failed`), `kubeclaw_turns_total` counts `failed`, the activity entry ends `failed`, `on_turn_post` gets `failed`, and the "turn finished" log line has `outcome=failed`. While the process drains, a non-refusal failure leaves the row `running` for the next process (`failed_row_left_running`, `EndingError::Other`).
- **The HTTP channel.** `reference/channel-http` passes `error.code` and `error.message` through verbatim in its done event; the channel adapter guide says the code set is open and an unknown code is rendered by its message.
- **Agent runs.** `turn/agent/run.rs` limits a run to the profile's `max_iterations` (held to `KUBECLAW_AGENT_MAX_ITERATIONS`); at the limit the run makes one tool-less call with `FINAL_REPORT_LINE` and ends with status `max_iterations` and a report that its parent receives as a normal result. It is not an error and never reaches `send_ending`.
- **Which tool calls create background tasks.** Three, each inserting a `task` row with `origin_turn_id` = the creating turn's id: a capability tool result with a `kubeclaw/task` handle (`task/create.rs`, source `capability`; the model reads `task <id> started: ...`), a registry tool that declares `background` (`task/background.rs`, source `job`; `task <id> started: background tool <name>...`) and `kubeclaw/start_agent` (`turn/agent/mod.rs`, source `agent`; the agent started text). A retried capability call answers an existing row (`task <id> is <status>`) and creates nothing. Inside an agent run no capability task is created (F8) and an in-line background tool creates no row. `task_instance_ref_idx` indexes `(channel_instance_id, conversation_ref)`.
- **Target scope gates.** `gateway/agent_runs.rs`: a body scope that fails validation is `400 target_scope_invalid: <why>`; with `KUBECLAW_TASK_NETWORK_POLICIES=true`, `scope_outside_ranges` refuses a `cidr` target inside `KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS` (`cidr target <net> lies inside a range the operator keeps out of task scopes`) or outside `KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS` (`cidr target <net> is not inside a range the operator allows for task scopes`), with the same `target_scope_invalid` code, at the run start, before any tool call. The allow-list is empty by default. `host` targets are not checked against either list.
- **Host and `cidr` targets.** Broker side (`crates/broker/src/decision/scope.rs`, `address.rs`): a `host` target admits the name and every address it resolves to that the broker's own address filter keeps; a `cidr` target admits an address inside it; the scope filter runs on the survivors of the broker's filter and never re-admits an address the filter refused (the cluster and `KUBECLAW_INTERNAL_RANGES` ranges, loopback, link-local, the API server, and for a `public` entry or a dynamic service also private and shared space outside the entry's or policy's `allow_private_cidrs`). Pod side: with per-task network policies on, a profile pod (a registry tool with an egress profile, or a sandbox of network `profile`) runs under a policy built from the scope's `cidr` targets only, TCP only; a `host` target gives it nothing. Without the gate such a pod is refused in a scoped run.
- **Redaction.** `crates/coordinator/src/output_rules/snapshot.rs`: a `redact` rule replaces each match with `[redacted]` or `[redacted: <label>]` and leaves the rest of the text; a `withhold` rule replaces the whole result with `tool output withheld`. Rules run before the guards, the model, the channel, the activity stream and the task row.
- **The chart and the API server.** `charts/kubeclaw` admits the API server for `coordinator`, `broker-dns` and `restricted-dns` twice: a NetworkPolicy rule for TCP 443 to `network.kubeAPIServerIP`/32 (default `10.96.0.1`, the `kubernetes` Service address) and a CiliumNetworkPolicy rule `toEntities: [kube-apiserver]` with no port. There is no port value. The chart requires Cilium. INSTALL already says the `secret-backend-kubernetes` component allows the post-DNAT ports 443/6443/8443.
- **Capability pods.** The chart renders no capability workload; a capability runs from its own chart (guide 5h). `deploy/reference/capability-namespace-networkpolicy.yaml` admits egress to the broker on 8443 and to `kube-dns` in `kube-system` on port 53 only. The chart has no `dnsConfig` or `hostAliases` value for any pod; tool and sandbox pods use the coordinator's fixed restricted resolver.

## 3. Requirements

### 3.1 (a) Result arguments

| # | Requirement |
|---|---|
| TR1 | Every `on_tool_result` request for a result whose `source` is `capability` carries `capability` (the capability's name) and `raw_tool` (the tool as the capability lists it): the native turn, a foreground or background agent run (model-started or capability-started), a scheduled turn, a task follow-up turn's own calls and `POST /v1/tool-calls`. The members are the same values `on_tool_call` sent for that call. The nested `/mcp` result keeps its members unchanged. |
| TR2 | A task-delivered result (`source: "task"`) carries `capability` = the task row's `capability` and `raw_tool` = its `origin_tool` exactly when the row's source is `capability` and `origin_tool` is not null. A `job` or `agent` task, and a capability task whose `origin_tool` is null, carry neither. `tool` stays the row's `capability` column (unchanged). A task result skipped for `core_text` is still not guarded. |
| TR3 | No other source (`builtin`, `registry`, `sandbox`) carries either member. Both or neither, always. No new member: in particular no `task_id` and no `target_scope` on native results (they keep their gateway-only meaning). |
| TR4 | Schema: `capability` and `raw_tool` are no longer gateway-only. Rules: both or neither (unchanged); required when `source` is `capability` (any `turn_kind`); allowed when `source` is `task`; forbidden for `builtin`, `registry` and `sandbox`. `calling_capability`, `task_id`, `target_scope` and `structured_content` stay gateway-only. The description says so in one sentence per rule. `additionalProperties` stays false. |
| TR5 | Joining the phases: on the native path the call and its result carry the same `_meta["kubeclaw/tool_use_id"]`; that id is the join key, and `capability` plus `raw_tool` let a guard key both phases by tool. A task-delivered result has its own synthetic id (`toolu_task_<32 hex>`) and does not join a call by id. A call stopped before dispatch has no result request (unchanged, and said next to the join rule). |
| TR6 | SDK: `OnToolResultArgs` keeps its fields; the doc comments of `capability` and `raw_tool` describe TR1 to TR3. No new public item, no version bump beyond the workspace's. |
| TR7 | Conformance: the C17 sample `on_tool_result` payload carries `"capability": "echo", "raw_tool": "echo"` (the names the `on_tool_call` sample uses), and the guide's C17 row quotes it. |
| TR8 | Regression: a capability that declares both tool hooks with scope `own_runs` and starts a background run whose profile names the capability's OWN tool gets one `on_tool_call` and one `on_tool_result` request for that tool, with `capability` and `raw_tool` equal in both and the same `kubeclaw/tool_use_id`. |

### 3.2 (b) The round-trip limit End

| # | Requirement |
|---|---|
| RL1 | A conversation turn (inbound, scheduled, task follow-up, a resumed one of these) that ends because it reached `MAX_TURN_ITERATIONS` round trips without a final reply ends with the wire error code `turn_round_trip_limit` (new constant `TURN_ROUND_TRIP_LIMIT_CODE`) and the message of RL3, through `send_end_coded_with_failures` with the turn's tool failures, exactly like the other coded Ends. |
| RL2 | "The background tasks it started" means: the `task` rows whose `origin_turn_id` is this turn's id, in this turn's channel instance and conversation ref, whose `status` is `running` when the End is built, in creation order (`created_at`, then `id`). These are exactly the tasks a tool call of this turn started (a capability `kubeclaw/task` handle, a `background` registry tool, `kubeclaw/start_agent`), including those started before a restart in an earlier execution of the same turn. Not included: a task a retried call answered but another turn created, a task the turn started that already ended, the children of a started agent task, any child task linked to a parent task (for example a run a capability task started), schedules. |
| RL3 | Exact message texts (`25` is `MAX_TURN_ITERATIONS`; ids are the hyphenated UUIDs the model was shown): no running task: `this turn stopped at its limit of 25 model and tool round trips; any background task it started keeps running and its result will arrive in this conversation`. One: `this turn stopped at its limit of 25 model and tool round trips; background task <id> that it started keeps running and its result will arrive in this conversation`. Two to ten: `this turn stopped at its limit of 25 model and tool round trips; background tasks <id1>, <id2>, ... that it started keep running and their results will arrive in this conversation` (ids joined with `, `). More than ten: the first ten as above followed by ` and <k> more` before ` that it started`, where `k` is the number left out. |
| RL4 | The read of RL2 is one store query (`kubeclaw_store::task::running_ids_of_turn`), made only when the limit is reached, read-only, under no fence. A read error is logged at `warn` (turn id, error) and the message is the no-task form; the End is still `turn_round_trip_limit`. |
| RL5 | Logging: for this ending, `send_ending` writes one `warn` line `turn stopped at the round-trip limit` with `turn_id`, `limit` (25) and `background_tasks` (the count named) instead of the `error` line `run_turn_body failed`; the "turn finished" info line carries `reason=round_trip_limit`. |
| RL6 | Unchanged for this ending: the stored row's end reason `failed`, `kubeclaw_turns_total{outcome="failed"}` (no new label value), the activity outcome `failed`, `on_turn_post` outcome `failed`, the transcript (the last batch's results stay stored), the tool failures on the End, and nothing is cancelled. |
| RL7 | Draining: the limit is deterministic (a resumed turn at 25 rows would stop again without a model call), so `EndingError::of` classifies it with the refusals: the row ends `failed` and the End is sent even while the process drains. It does not become a refusal anywhere else (`is_refusal` and the `refused` outcome are unchanged). |
| RL8 | Agent runs keep their own limit unchanged: a run at `max_iterations` already ends with a final report and status `max_iterations`, which its parent receives as an ordinary result; there is no End and no user-facing error to replace. |
| RL9 | Every other turn error keeps `turn_error` and its existing text. `TURN_ERROR_MESSAGE` is unchanged. Sinks that do not override the coded method (test sinks, internal sinks) receive the RL3 text through `send_end`, as for the other coded Ends. |

### 3.3 (c) Docs

| # | Requirement |
|---|---|
| DL1 | Two gates on a `cidr` target, in the guide (5q "The target scope" paragraph and recipe 9's checklist) and INSTALL ("Per-task network policies", the allow-list paragraph): the operator's allow-list (`KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS`, with the deny ranges) and the task's own scope; a `cidr` target outside the allow-list fails every start that sends it, before the run's first tool call with `400 target_scope_invalid: cidr target <net> is not inside a range the operator allows for task scopes`, which reads like a scope bug but is fixed only by the operator; how to tell the operator's two texts from a scope problem. Exact texts in 5.3. |
| DL2 | Host versus `cidr` targets, in the guide (5q) and INSTALL ("Task target scopes"): a profile pod gets TCP only to `cidr` targets and nothing from a `host` target; a sandbox on the broker network reaches `host` targets through the broker; a target the engine must reach from a profile pod at a private address needs a `cidr` target (a `/32` is enough) that the allow-list covers and the deny ranges do not; the scope never reopens an address the broker refuses; an example scope with both forms. Exact texts in 5.3. |
| DL3 | Redaction in place, in the guide (5e-1) and INSTALL ("Output rules"): a redaction replaces only the match and keeps the line; a line containing `[redacted]` or `[redacted: <label>]` is the filtered text, not the tool's output; an engine must not quote it back as evidence or compare it with an original; guards see the redacted text. Exact texts in 5.3. |
| DL4 | The API server's port and capability DNS: INSTALL ("Install with Helm") says how the chart admits the API server (the 443 rule to `network.kubeAPIServerIP` and the port-less `kube-apiserver` entity rule, which is what admits the post-DNAT port: 8443 on minikube, 6443 on kubeadm, 443 on most managed clusters) and that the port is not a value; the guide (5h "The network") says a capability chart that calls the Kubernetes API needs egress to the API server's real address and port (or the Cilium entity) and that `dnsConfig`, `dnsPolicy` and `hostAliases` are the capability chart's own pod fields, with what that implies for the broker. No chart change (5.4). Exact texts in 5.3. |
| DL5 | The (a) and (b) docs: the guide's "What you receive" (5n-1) and C17 row; the channel adapter guide's error-code table; INSTALL's turn limits list; CHANGELOG; PROJECT-STATE status row, "Current numbers" bullet and risks. Section 6. |
| DL6 | Hygiene: requirement ids appear only in this spec, never in code, tests or other docs. No local path, personal name, branch or worktree name, commit id, the words the public docs avoid, or outside product name in committed text. The integrator and their product are not named anywhere. |

## 4. Design: (a) and (b)

### 4.1 (a)

- `hooks.rs`: `ToolResultCall` gains `pub capability: Option<&'a str>` and `pub raw_tool: Option<&'a str>` (doc: set together, only for `Capability` and for a `Task` of a capability row). `tool_result_args` adds both when both are `Some` (insertion after `turn_kind`, before `agent_started_via`; the member order of a JSON object is not a contract but the goldens pin it), with a `debug_assert!` that they are both-or-neither, are `None` for `Builtin`, `Registry` and `Sandbox`, and are `Some` for `Capability`.
- `turn/mod.rs` `finish_call`: the `match &tool.source` that maps the source also yields the pair: `ToolSource::Capability { capability, raw_tool_name }` gives `(Some(&capability.name), Some(raw_tool_name))`, every other arm `(None, None)`.
- `TaskInjection` gains `pub capability_tool: Option<(String, String)>` (`(capability, origin_tool)`), set by both `delivery.rs` constructors to `(row.source == "capability").then(...)` over `row.origin_tool` (none when it is null). `body.rs` passes it into `ToolResultCall`.
- Schema per TR4: drop `capability` and `raw_tool` from the gateway-only `anyOf`; add a second `allOf` element: `if source == "capability" then required [capability, raw_tool]`, `else if source == "task"` nothing more, `else not anyOf required capability / raw_tool`. Keep `dependentRequired`.
- The gateway path (`tool_result_args_for`) is unchanged.

### 4.2 (b)

- `crates/store/src/task.rs`: `pub async fn running_ids_of_turn(pool: &PgPool, channel_instance: &str, conversation_ref: &str, origin_turn_id: &str) -> anyhow::Result<Vec<TaskId>>`: `SELECT id FROM task WHERE channel_instance_id = $1 AND conversation_ref = $2 AND origin_turn_id = $3 AND status = 'running' AND parent_task_id IS NULL ORDER BY created_at, id` (served by `task_instance_ref_idx`; no new index, no migration).
- `turn/mod.rs`: `pub const TURN_ROUND_TRIP_LIMIT_CODE: &str = "turn_round_trip_limit";` next to the other coded-End constants; `pub struct RoundTripLimit { pub running_tasks: Vec<uuid::Uuid> }` with `Display` = `round_trip_limit_message(&self.running_tasks)` and `std::error::Error`; `pub fn round_trip_limit_message(ids: &[uuid::Uuid]) -> String` builds RL3.
- `body.rs`: the `bail!` becomes: read RL2 (RL4 on error), then `return Err(anyhow::Error::new(RoundTripLimit { running_tasks }))`.
- `send_ending`, `Ending::Finished(Err(e))`: when `e.downcast_ref::<RoundTripLimit>()` is `Some(l)`, the RL5 warn line and `send_end_coded_with_failures(turn_id, TURN_ROUND_TRIP_LIMIT_CODE, &l.to_string(), trail.failures())`; otherwise unchanged. `wire_error_text` also gains the arm (returns the RL3 text) so the pure mapping stays total. `ending_outcome` returns `("failed", Some("round_trip_limit"))` for it. `EndingError::of` puts it with `Refusal` (RL7).

## 5. Design: (c)

### 5.1 Where

| Note | Guide | INSTALL |
|---|---|---|
| Two gates | 5q, "The target scope" paragraph (after the allow-list sentence); recipe 9 "A failure checklist", one bullet | "Per-task network policies", end of the allow-list paragraph |
| Host and `cidr` | 5q, same paragraph, after DL1's text, with the example | "Task target scopes", after the table row on profile pods |
| Redaction | 5e-1, after the first paragraph | "Output rules" paragraph, after the `redact` sentence |
| Chart and DNS | 5h "The network", new last paragraph | "Install with Helm", new paragraph after "Model egress, extra variables and what to put where" |

### 5.2 Verification already done

The texts quote: `target_scope_invalid` and both range texts (`gateway/agent_runs.rs`); the variable names (`config` and INSTALL's variable table); the redaction markers (`output_rules/snapshot.rs`); the chart's rule shapes and `network.kubeAPIServerIP` (`charts/kubeclaw/templates/networkpolicies.yaml`, `ciliumnetworkpolicies.yaml`, `values.yaml`); the broker's scope filter order (`decision/scope.rs` `filter_dial`, `decision/address.rs`). The docs task re-reads each before writing (the tree may move).

### 5.3 Exact texts

DL1, guide 5q (appended to the paragraph that ends "...which the list does not check."):

> Two gates decide a `cidr` target, and they belong to different people. The operator's gate: with per-task network policies on, `KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS` (empty by default) must cover the target and `KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS` must not. Your gate: the target scope you send, which the broker applies to every call of the task's runs. A `cidr` target outside the operator's list fails every start that sends it, before the run makes its first tool call, with `400 target_scope_invalid: cidr target <net> is not inside a range the operator allows for task scopes`; it reads like a fault in your scope, but only the operator can fix it. The message tells them apart: `is not inside a range the operator allows` and `lies inside a range the operator keeps out of task scopes` are the operator's lists, and any other `target_scope_invalid` message names a problem in the scope you sent.

DL1, guide recipe 9 (new bullet, last):

> - **Every start is `400 target_scope_invalid`.** If the message says `is not inside a range the operator allows for task scopes`, your scope is fine and the operator's allow-list lacks the range (5q, "The target scope"); ask for it, or use `host` targets where a broker-mediated tool is enough.

DL1, INSTALL (appended to the allow-list paragraph, before "Recipe:"):

> The list is the first of two gates on a `cidr` target; the second is the task's own target scope, which the capability writes. A scope that names a `cidr` target outside this list fails at every start, before its run's first tool call, with the `target_scope_invalid` text above, and the capability's author sees what looks like an error in their scope: when an author reports one, check this list first.

DL2, guide 5q (after DL1's text):

> `host` and `cidr` targets reach different things. A broker-mediated call (a capability or registry tool through the broker, a sandbox on the broker network) is admitted by a `host` target for the name and every address it resolves to, and by a `cidr` target for an address inside it. A profile pod (a registry tool with an egress profile, or a sandbox of network `profile`, which run only with per-task network policies on) gets direct TCP only to the `cidr` targets: a `host` target opens no path from it to the target (the pod keeps only what every scoped pod keeps, the broker and the restricted resolver, and cluster DNS on port 53 when its profile asks for cluster DNS). So a target that a profile pod must reach needs a `cidr` target, a `/32` for one address, which the operator's allow-list covers and the deny ranges do not; when the same host is also called through the broker, keep a `host` target for it as well. A scope never reopens an address the broker refuses (the cluster's own ranges, loopback, link-local, the API server, and private space that a `public` entry or a dynamic service does not allow): that is the operator's catalog. For example: `{"targets": [{"host": "app.internal.example", "ports": [443]}, {"cidr": "10.20.30.5/32", "ports": [443]}]}`.

DL2, INSTALL ("Task target scopes", after the row on profile pods):

> A `host` target does not reach a profile pod: the per-task policy is built from the `cidr` targets only. An engine that runs a profile sandbox against an address therefore needs a `cidr` target for it (inside `KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS`, outside the deny ranges), usually next to a `host` target for its broker-mediated tools. A target scope never widens the broker's own address filter: a name that resolves to an address the broker refuses stays refused whatever the scope says.

DL3, guide 5e-1 (new paragraph after the first):

> A redaction is in place: only the matched text is replaced, and the rest of the line, the block and the result stay. A line that contains `[redacted]` or `[redacted: <label>]` is therefore not what your tool returned. Do not quote such a line back as evidence, compare it with an original or parse it as your own output; keep the original in your own store if you need it. The `on_tool_result` guards, the model, the channel, the activity stream and the task row all see the redacted text.

DL3, INSTALL (after the sentence that defines `redact`):

> A redaction is in place: the rest of the result is kept, so a quoted line that contains the marker is the filtered text, not the tool's output. Tell the authors of capabilities that check evidence against their tools' output which tools your rules name.

DL4, INSTALL ("Install with Helm", new paragraph):

> **The API server's port.** The chart lets the coordinator and the two resolvers reach the API server through two rules: a NetworkPolicy rule for TCP 443 to `network.kubeAPIServerIP` (the `kubernetes` Service address) and a CiliumNetworkPolicy rule to the entity `kube-apiserver`, which names no port. A policy is applied after the Service address is translated to the API server's own address and port (8443 on minikube, 6443 on kubeadm clusters, 443 on most managed clusters), so the entity rule is the one that admits the connection, and the port is not a chart value. A capability chart of your own that calls the Kubernetes API needs the same: egress to the API server's real address and port (`kubectl get endpointslice -l kubernetes.io/service-name=kubernetes`) or, on Cilium, `toEntities: [kube-apiserver]`. A rule for 443 to the Service address alone is not enough. The chart renders no capability workload, so it has no `dnsConfig` or `hostAliases` values for one: those are fields of the capability chart's own pod spec (author guide 5h, "The network").

DL4, guide 5h "The network" (new last paragraph):

> If your capability calls the Kubernetes API, add egress to the API server's real address and port to your policy: Kubernetes applies the policy after the `kubernetes` Service address is translated, so the port is the API server's own (8443 on minikube, 6443 on kubeadm, 443 on most managed clusters; `kubectl get endpointslice -l kubernetes.io/service-name=kubernetes`), or on Cilium use `toEntities: [kube-apiserver]`. KubeClaw's chart does not deploy your pod, so `dnsPolicy`, `dnsConfig` and `hostAliases` are yours to set in your own chart: a pod whose resolver cannot see cluster DNS sets `dnsConfig.nameservers` (and admits that resolver in its egress policy; the reference policy admits `kube-dns` on port 53 only), or pins names with `hostAliases`. A name you pin is resolved by your pod only: a call through the broker is resolved by the broker, which never reads your pod's resolver or hosts file.

### 5.4 No chart change

The port belongs to the Cilium entity rule the chart already renders, and the chart requires Cilium, so the chart's own pods already reach the API server on its real port; a port value would only matter for the NetworkPolicy rule, which Cilium unions with the entity rule. The chart deploys no capability pod, so a `dnsConfig` or `hostAliases` value would have nothing to apply to, and tool and sandbox pods must keep the coordinator's restricted resolver. The chart is generated from `deploy/overlays/production` by `scripts/chart/generate.py`, so even a small value is a generator change. Nothing is gained; the gap is documented instead.

## 6. Docs and files to change

- `docs/capability-author-guide.md`: 5n-1 "What you receive": one sentence after the first payload sentence: `A capability tool's result (\`source: "capability"\`) also carries \`capability\` and \`raw_tool\`, the pair \`on_tool_call\` sent for the call, and a background task's result (\`source: "task"\`) carries them when the task was started by a capability tool that the task row recorded; on the native path the call and its result share \`kubeclaw/tool_use_id\`, which is how you join the two phases (a task's result has its own id).`; in the nested-result sentence, "these members appear only then" becomes "these members appear only then (`capability` and `raw_tool` excepted, see above)". The C17 row's `on_tool_result` sample gains `,"capability":...,"raw_tool":...`. Plus DL1 to DL4.
- `docs/channel-adapter-guide.md`: the error-code table gains a row after `turn_timed_out`: `| \`turn_round_trip_limit\` | the turn reached its limit of 25 model and tool round trips and stopped; the message says so and names the background tasks it started that are still running | yes |`.
- `docs/INSTALL.md`: the turn limits list (next to `KUBECLAW_TURN_MAX_SECONDS`) gains a bullet: `**The round-trip limit** (fixed, 25 model calls with their tool batches per turn): a turn that reaches it ends with \`turn_round_trip_limit\` and the fixed message, which names the turn's background tasks that are still running; it logs \`turn stopped at the round-trip limit\` (a \`warn\` line with the turn id, \`limit\` and \`background_tasks\`). Tasks keep running and deliver as usual. A subagent run has its own limit (\`max_iterations\`) and ends with a report instead.` Plus DL1 to DL4.
- `crates/proto/schemas/hook-on-tool-result-args.schema.json`: TR4.
- `CHANGELOG.md` `[Unreleased]`, Changed: (1) `kubeclaw.on_tool_result` arguments: `capability` and `raw_tool` on every capability tool result and on a capability task's result that recorded its tool; the schema requires them with `source: "capability"`, allows them with `source: "task"`, and no longer ties them to `turn_kind: "gateway"`; a guard that took `capability` as the mark of a nested call must read `turn_kind`. (2) Channel wire: a turn stopped at the round-trip limit ends with `turn_round_trip_limit` and a fixed message naming its running background tasks, instead of `turn_error` with the generic text. (3) Conformance (capability): the C17 `on_tool_result` sample carries `capability` and `raw_tool`. No operator rollout section.
- `docs/PROJECT-STATE.md`: a status row "Tool result ids and the round-trip limit End"; a "Current numbers" bullet (no migration; one wire code; no variable, metric, RBAC rule, network rule, chart value or route; highest accepted risk 616, next is 617, verify at rebase); risks 615 and 616 (section 7).
- `docs/DOC-TESTS.md`, `e2e/gate/no-cluster.txt`, `e2e/gate/baseline-durations.txt`: the new docs test `docs_tool_result_ids_round_trip`.
- Pins that move: every test that asserts an exact `on_tool_result` payload with `source` `capability` or a capability task's `task` payload (found by grep in the plan), the schema unit tests in `hooks.rs`, the SDK tests, the conformance sample test, and `crates/coordinator/tests/turn_loop.rs` (the generic message for the looping model).

## 7. Risks

- **615. A guard that inferred a nested call from `capability` now misreads native results (tool result ids).** Until now only a nested `/mcp` result carried `capability` and `raw_tool`; a guard written against that may treat every capability result of a turn as nested. The schema description, the guide and the CHANGELOG say `turn_kind: "gateway"` is the only mark of a nested result. A strict validator that refused the members outside `gateway` refuses native results until it takes the new schema; a closed guard then withholds every capability result. Cheap check: validate the guard's parser against the published schema.
- **616. The round-trip limit End names tasks from a read made as the turn ends (round-trip limit).** A task that ends between the read and the user reading the message is named as still running; a task whose result was already delivered is not named although the turn started it; and the read misses nothing that the turn started, but a read error falls back to the no-task text with a `warn` line. The message is advice, not a record: the task views are the record.

## 8. Tests

Each command runs one test binary.

### 8.1 Unit

- `hooks.rs`: the `tool_result_args` golden gains the pair for `Capability`, and for `Task` with and without the pair; no other source carries it; the schema test: a native capability result without the pair is refused, with it accepted under every `turn_kind`; a task result with or without the pair accepted; `capability` alone refused; the pair on `builtin`, `registry`, `sandbox` refused; the gateway cases unchanged (the "gateway result without callee members" case now refused, because its `source` is `capability`).
- `task/delivery.rs`: `build_injection` and `build_group_injection` set `capability_tool` for a capability row with an origin tool, and `None` for a null origin tool, a `job` row and an `agent` row.
- `turn/mod.rs`: `round_trip_limit_message` for 0, 1, 2, 10 and 12 ids (exact RL3 strings); `wire_error_text` of a `RoundTripLimit`; `ending_outcome` gives `("failed", Some("round_trip_limit"))`; `EndingError::of` is `Refusal`; `TURN_ROUND_TRIP_LIMIT_CODE == "turn_round_trip_limit"`.
- `capability-sdk/tests/hooks.rs`: a native capability result and a task result with the pair parse; a registry result still has neither.
- `conformance/capability` `hook_sample.rs`: the sample validates and carries the pair.

### 8.2 Integration (real Postgres)

- `crates/coordinator/tests/hook_scope_own_runs.rs`: TR8 (the guard's own tool `echo__say` in a run `echo` started: one request per phase, the pair `echo`/`say` in both, the same tool use id, `turn_kind: "agent_run"`, `agent_started_via`).
- `crates/coordinator/tests/guard_hooks_turn.rs`: the exact payload test gains the pair for `mail__peek`.
- `crates/coordinator/tests/background_tasks_delivery.rs`: a delivered capability task whose row has an origin tool sends the pair; a job task does not (existing exact payloads updated where their rows record an origin tool).
- `crates/store/tests/task.rs`: `running_ids_of_turn` returns only `running` rows of that turn id, instance and ref, in creation order, and excludes a running child row that carries the turn's origin but has a parent.
- `crates/coordinator/tests/turn_round_trip_limit.rs` (new): a model that always calls a tool; no task: code and the no-task text; one capability task (a `kubeclaw/task` handle, retried on later calls with the same external id): the one-task text with its id and one task row; two tasks (two tools, two handles): the two-task text in creation order; a task set `completed` before the limit is not named; the End carries the turn's tool failures; the row ends `failed`.
- `crates/coordinator/tests/turn_loop.rs`: the looping-model test asserts the no-task text.

### 8.3 Cluster e2e (compile-checked by the builder, run by the controller)

- `e2e/tests/capability_background_runs.rs`: an `own_runs` result guard (`echo`, with `include_content`) judges its own tool `echo__echo` called inside a run it started: the run's call carries echo's `guard-withhold` trigger in the tool's output and the guard's `result_denied` row is written once; the ordinary turn of the same user with the same call writes none.
- `e2e/tests/turn_control.rs`: with a new fake-llm directive `LOOP_CALL_TOOL:<name>:<json args>` (every reply in that conversation's turn is the same tool call), a turn ends with `turn_round_trip_limit` in the adapter's output.

### 8.4 Docs test

`e2e/tests/docs_tool_result_ids_round_trip.rs`: the 5n-1 sentence and the nested exception, the C17 sample, the schema's rules (read from the JSON), the error-code table row, the INSTALL limits bullet, the DL1 to DL4 texts, the CHANGELOG lines, the PROJECT-STATE row, bullet and both risk headings, the DOC-TESTS and gate lines, and the words the public docs avoid over the new text. It names no requirement id.

## 9. Out of scope

- Raising, configuring or per-profile limits for conversation turns; a summary call at the limit (agent runs have one; a turn has a user to ask instead).
- Cancelling the tasks a stopped turn started; any change to task delivery.
- `task_id` or `target_scope` on native results; a new `turn_kind`.
- A chart value for the API server port, `dnsConfig` or `hostAliases` (5.4).
- The reported missing result deliveries beyond the payload gap: no code path was found; runtime evidence would be needed.

## 10. Rollout

One release, no migration. There are no current deployments; the CHANGELOG lines are the notice.
