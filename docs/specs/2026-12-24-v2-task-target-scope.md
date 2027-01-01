# v2 per-task target scope and egress path rules: an engagement's targets enforced at the broker and at layer 3, plus request rules on catalog entries

Status: Part 1 built; Part 2 built behind `KUBECLAW_TASK_NETWORK_POLICIES` (off by default), with the cluster e2e run and passed on Cilium with the Envoy data plane (see "As built (Part 2)" at the end). Paths are relative to the repository root. It builds on `docs/specs/2026-12-19-v2-envoy-egress.md` (the shared decision module in `crates/broker/src/decision/`, which both data planes call), `docs/specs/2026-12-20-v2-egress-path-rules-draft.md` (the catalog rules this implements, sections 1 to 5), `docs/specs/2026-12-22-v2-capability-background-runs.md` (capability-started background runs under a parent task), `docs/specs/2026-10-26-v2-egress-profiles.md` (operator egress profiles, which this amends) and `docs/specs/2026-12-23-v2-task-workspaces.md` (task-scoped warm pods). The implementation is two parts, marked in every rule: Part 1 (scope storage, the start API, the token claim, broker enforcement on both planes, catalog path rules, guard payload and run view) and Part 2 (the per-task NetworkPolicy). Part 1 is safe on its own: with the gate off (the default), a scoped task refuses every pod that would carry an operator egress profile (TS28); with the gate on, Part 2 lets those pods start under the task's own policy, except a conversation-scoped warm sandbox of network `profile`, which stays refused in both states (TS28, TS34).

Amended by `docs/specs/2026-12-25-v2-token-binding.md` (TS13: the token types now include `broker-job` and the shapes of `broker-scoped`; TS18: the peer address is an authentication input of the broker, still never a scope input).

Amended by `docs/specs/2026-12-27-v2-scoped-egress-bound.md` (TS33, TS34: a `cidr` target must also lie inside `KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS`; the scope can narrow at layer 3 too).

Amended by `docs/specs/2027-01-01-v2-task-bound-tool-calls.md` (TS8: the API-key start passes the bound task as `scope_from` for a direct tool call bound to a capability task, else nothing; TS6: a direct tool call bound to a task counts like an agent child row for `target_scope_too_late` while its run row exists; section 3: such a call inherits the task's scope).

## 1. Context and request

Engines that run security-assessment style work (scans, crawls, probes) are ported into KubeClaw as capabilities. Their long jobs run as capability-started background agent runs, and those runs call tools and sandboxes that open network connections. An engagement names the targets such work may touch. Nothing today ties a task to its targets: the broker decides per catalog entry and per token, never per task, and a pod that carries an operator egress profile can reach whatever that profile's operator-written NetworkPolicy allows, for every task alike.

The request: let a capability declare, when it starts a run, the targets of the engagement (hosts, address ranges, ports and, for HTTP, request paths); make every egress decision of that task's calls stay inside them, on both broker data planes; and keep raw layer 3/4 traffic of the task's pods inside them too, which the broker cannot see. Alongside it, implement the catalog-level method and path rules of the egress path-rules draft with the same matcher, so operators can narrow an entry for everyone and engines can narrow a task further.

Constraints: with no scope everything behaves exactly as today; a scope can only narrow (every check is an extra AND on top of the catalog, the token and the profile); fail closed on every unreadable, oversize, unknown or missing input; coordinator HA is active/active (rows are the truth, any replica may act); public repository hygiene.

## 2. Facts the design rests on (verified in the tree)

Broker decision
- `crates/broker/src/decision/mod.rs`: `decide` dispatches on `RequestMeta.mode` (`Path`, `Connect`, `WebSocket`) to `path::decide_static` (Host and Range entries), `public::decide_public`, `dynamic::decide_dynamic` (`/s/<uuid>`), `connect::tunnel`, `connect::public_or_tcp` and `websocket::decide_websocket`. Both planes build a `RequestMeta` and call it: the Rust handlers, and `crates/broker/src/envoy/authz.rs` (ext_authz). The Envoy plane carries the verdict's `Deny`, `remove_headers` and `set_headers`; nothing else is plane specific. `RequestMeta.peer` exists and is unused.
- `decision/token.rs` `verify_capability` is the one token check of every path-mode route: `KeyRing::verify` (`crates/broker/src/token.rs`), then the claims must name the entry id. The callers keep only `Actor::of(&claims)`; the claims are dropped. `CatalogEntry::auth_required` is true for a Range, Public or Tcp entry and for a Host entry exactly when it has a `credential_ref`: a Host entry without one never verifies a token.
- Order in `decision/path.rs` `run`: the `..` traversal check, `authenticate`, `destination` (static for Host, parsed for Range), `refuse_literal`, `stamp`, `resolve`. `public.rs` and `dynamic.rs` have the same shape with their own destination parsing. The path forwarded upstream is `url_serialised(..)` of the request path (dot segments removed by the URL parser). `proxy::has_dotdot_segment` refuses `..` after one percent-decode.
- `decision/address.rs` `check` is the one place a path-mode destination is resolved and filtered for the static, public, dynamic and tunnel policies; `check_connect` (with `public::pick_connect_dial`) picks the pinned address of a public or tcp CONNECT. The returned list is the list dialled (`PinnedResolver`, `PinGuard`).
- `Reason` (`crates/broker/src/egress_report.rs`) is the closed set of 13 refusal reasons (`Reason::ALL`); the coordinator ingest (`crates/coordinator/src/gateway/egress_events.rs` `validate`) accepts exactly `Reason::ALL`, `crates/coordinator/src/turn/egress_tag.rs` `PHRASES` renders them. The wire event carries `dest` as `host:port` only, never a path or query. `audit_line` has a fixed format with no path parameter; `public_audit_text` states there is deliberately none.
- The Envoy listener config sets `normalize_path: false`, `merge_slashes: false` and `path_with_escaped_slashes_action: KEEP_UNCHANGED` (`crates/broker/envoy/envoy.yaml`), so both planes see the request path as the client sent it.
- Broker tokens: `Claims` has `typ`, `creds`, `svc`, `tid`; `KeyRing::verify` requires `typ == "broker"`, `verify_tunnel` requires `typ == "tunnel"`, `verify_delegation_with_exp` requires `typ == "delegation"`. `DelegationClaims` is a struct literal at every mint site.

Coordinator
- `crates/store/src/task.rs`: `NewTask` is a struct literal at five production sites (`crates/coordinator/src/task/background.rs` job tasks, `task/create.rs` capability tasks, `turn/agent/mod.rs` model-started runs, `turn/agent/capability_bg.rs` capability-started runs, `turn/agent/api.rs` API-key runs) and every one funnels into `create_task_inner`, the only production `INSERT INTO task`. A parent-linked start runs `lock_parent`, which takes the parent row `FOR UPDATE` before anything is written (`PARENT_STATE_SQL`, then the child count and the nested-call budget). A capability task has no `parent_task_id`; every run started under it does.
- `TurnContext::scope_task()` is `Some` only for `TurnKind::AgentRun` with a scope task; a capability-started run's scope task is its parent capability task. A run inherits its parent's scope task (`inner_context_with`). `run_agent` and `start_agent` are not offered to a capability-started run (`nests` needs `started_via.is_none()`), so no run, job or agent task is created inside one today except background registry tool tasks and capability tasks started by a capability tool.
- `POST /v1/agent-runs` (`crates/coordinator/src/gateway/agent_runs.rs`, `agent_runs_bg.rs`): the body goes through `turn/agent/mod.rs` `validate_run_body`, which shares `parse_args` with the model's `run_agent` tool and rejects unknown keys; `RunBody` is the validated result. A background start needs a Task delegation of the capability's own task. The view is `agent_runs_bg::view_json` over `ChildRun` (`crates/store/src/agent_run.rs`, `CHILD_RUN_SELECT`).
- `uses.agents` entries are `AgentUse::Name` or `ScopedAgentUse` (`deny_unknown_fields`: `tools`, `approvals`), stored as JSONB and validated by `manifest-capability.schema.json` and `admin/validation.rs`.
- Tool Jobs: `crates/coordinator/src/jobs/k8s/foreground.rs`, `background.rs` and `mod.rs` (`warm_start`) each call `K8sJobRunner::egress_for` (`jobs/k8s/egress.rs`; replaced by `egress_for_scope` in Part 2) and pass the profile to `build_job_spec_with` / `build_warm_pod` (`jobs/k8s/spec.rs`), which sets the pod label `kubeclaw.io/egress-profile=<name>` beside `kubeclaw.io/workload: "true"`. The static policy `kubeclaw-workload-egress` (`deploy/base/networkpolicy.yaml`) selects the workload label and allows only the broker on 8443 and `restricted-dns`; the operator's own policy selects the profile label; allows are a union. A foreground or background Job's broker token is minted in the runner (`mint_with_services`); `ToolInvocation` carries no scope.
- A scoped-capable run may use any sandbox the listing offers: `turn/sandbox.rs` `hidden_from` returns false whenever a scope task exists, so a conversation-scoped warm pod (shared with the conversation's other work) is reachable from a run. A warm pod holds no broker token.
- Sweeps: `task/warm_sweep.rs` and `task/volume_sweep.rs` run from `task_tick`, leader only, at most every 30 s and 60 s, bounded and panic-caught; the Kubernetes runner is behind the `JobRunner` trait (a fake and a disabled implementation exist).
- `crates/coordinator/src/config.rs`: `parse_true_false` for switches; every variable is in the env-name list checked by the docs tests. The coordinator Role `coordinator-jobs` (`deploy/base/coordinator-rbac.yaml`) grants `get` on one named NetworkPolicy and nothing else on the kind.
- Guard payload: `turn/hooks.rs` `tool_call_args_for`, pinned by `crates/proto/schemas/hook-on-tool-call-args.schema.json` (`additionalProperties: false`).

## 3. Goals, non-goals, anti-goals

Goals
- A capability starting a background run can bind the engagement's targets to it once; every sibling run of the same capability task shares that scope.
- Every broker decision of a scoped task's calls (HTTP path mode, public path form, dynamic services, WebSocket, public and tcp CONNECT) stays inside the scope, identically on the Rust and the Envoy plane, with a refusal that says so (`out_of_scope`, `path_not_allowed`).
- When the operator opts in, raw layer 3/4 traffic of a scoped task's pods stays inside the scope's address ranges, by a per-task NetworkPolicy the coordinator writes and removes.
- Operators can add method and path rules to Host and Public catalog entries (draft sections 1 to 5), enforced by the same matcher on both planes.
- Engines can read the scope back (run view) and pre-filter arguments (guard payload).
- Default behaviour is unchanged: no scope, no rules, no new variable, no new RBAC.

Non-goals
- No per-tool manifest scopes (draft section 6a): deferred to a later step; the matcher, the token claim encoding and the reason set built here are what it will reuse.
- No catalog `requests` on dynamic-service (`/s/`) rows: services already carry `path_prefix`, and a row column plus a descriptor field is a token format change of its own. A scope's per-target `requests` do apply to `/s/` requests.
- No rules on CONNECT, `tcp`, `range`, `tunnel` or `verify` entries (draft non-goals); no body, query or header matching; no per-person path grants.
- No scope on model-started or API-key runs, on conversation turns or on foreground runs (except a direct tool call bound to a scoped capability task, which inherits that task's scope: `docs/specs/2027-01-01-v2-task-bound-tool-calls.md`); no way to add, change or remove a scope after it is set.
- No allowed-request audit store: refusals are stored (egress events), allowed requests stay in the broker's stderr audit lines.
- A capability pod's own egress, a model turn on the capability task itself, and the coordinator's own calls are not task-attributable and are not scoped (documented limits, section 12).
- Host names are not expressible at layer 3: the NetworkPolicy covers address ranges only; host targets are reached by the broker only.
- Protocols other than TCP, and ICMP, are not permitted to scope targets by the generated policy.

Anti-goals (what must never become true)
- A scoped token, delegation or pod must never be treated as unscoped by any component, old or new: an unknown scoped token fails closed.
- Nothing a task, a tool or a capability sends can set, widen, change or remove a scope; there is no update path, in code or in SQL, once a scope is set.
- A scoped call whose scope cannot be read, whose token cannot carry it, or whose network rules cannot be applied is refused; it is never downgraded to an unscoped call.
- The scope check never runs after a secret was read or an address was dialled: a refused request resolves nothing it need not and reads no secret.
- A path rule never lets an encoded or doubled separator, a method override or a trailing-slash difference move a request out of its rule.

## 4. Decision table (TS1 to TS43)

`P1` and `P2` mark the implementation part.

| # | Part | Rule |
|---|---|---|
| TS1 | P1 | Scope shape: `{"targets": [<target>, ...]}`. A target has exactly one of `host` (a DNS name or `*.<suffix>`) or `cidr` (an IPv4 or IPv6 network); optional `ports` (default `[80, 443]`), optional `requests` (`{allow?, deny?}`, the catalog rule syntax of TS21), optional `connect` (boolean, only with `requests`). Unknown members at any level are refused. Ports are TCP. |
| TS2 | P1 | Limits: at most 16 targets; at most 32 `requests` rules in all (allow and deny, all targets); a rule path at most 96 bytes; at most 4 methods per rule; at most 8 `ports` entries per target; the canonical serialisation at most 2048 bytes; an IPv4 `cidr` no wider than /8 and an IPv6 `cidr` no wider than /32; a `*.suffix` host needs at least two labels after the `*.`. A violation is a 400 `target_scope_invalid` naming the limit (section 6.1). |
| TS3 | P1 | Canonical form: hosts lower-case, punycode, no trailing dot; `cidr` as the normalised network (host bits must be zero or the scope is refused); ports sorted, deduplicated and merged into ranges; methods upper-case, sorted; rules sorted by path then methods; targets sorted by canonical text; exact duplicate targets refused. Storage, the token claim and equality all use this form. |
| TS4 | P1 | Storage: `task.target_scope JSONB` and `task.target_scope_root UUID`, both set or both null (CHECK); the root is the capability task the scope was first set on. A trigger refuses any UPDATE that changes a non-null scope or root, and any first set on a row whose root would not be its own id. No FK on the root. Migration 0125 (section 5). |
| TS5 | P1 | Who sets it: only the capability, in the body of a background `POST /v1/agent-runs` as `target_scope`. `background: true` is required (`target_scope needs background: true` otherwise). The model's `run_agent`/`start_agent` arguments, API-key run starts and every other start refuse the member as an unexpected argument or never read it. |
| TS6 | P1 | Start semantics, all inside the start transaction after `lock_parent` has the capability task row `FOR UPDATE` (which every capability-started run takes, scoped or not, so these checks cannot race any sibling start): body scope absent and the task scoped: inherit; absent and unscoped: unscoped, unless the entry is `scoped: true` (TS7: 400 `target_scope_required`); present and the task unscoped: set it (`UPDATE ... SET target_scope, target_scope_root = id`), refused 409 `target_scope_too_late` if the task already has any agent child row, ended or not; present and the task scoped: the canonical values must be equal, else 409 `target_scope_conflict`. A refusal writes nothing and spends no budget. |
| TS7 | P1 | `uses.agents` object entries gain `scoped: true`: a run of that profile whose task ends up without a scope is refused (TS6). Without it `target_scope` is still accepted. The schema's `anyOf` and `uses_name_errors` accept `scoped` as the third way to be an object entry. An old coordinator fails closed on the new member (`deny_unknown_fields`). |
| TS8 | P1 | Inheritance choke point: `NewTask` gains a mandatory `scope_from: Option<Uuid>` (no default; every literal names it). `create_task_inner` inserts `target_scope` and `target_scope_root` as a subselect of the named row, in the insert statement. The five constructors pass: capability-started run, the locked parent; model-started run, job task and capability task, `ctx.scope_task()`; API-key run, `None` (the only `None`; a source scan test pins it). Inheritance never follows `parent_task_id`. Today a capability-started run cannot reach `run_agent`/`start_agent`; the store invariant holds regardless. |
| TS9 | P1 | Narrow only: no route, tool or SQL path widens or changes a scope. A task started under a scoped run keeps the root of the original scope, so a policy and an audit trail are keyed by one id for the whole engagement. |
| TS10 | P1 | `ScopeClaim` (`Unscoped` or `Scoped { root, scope }`) is a mandatory parameter of every `KeyRing` mint of a broker token (`mint`, `mint_until`, `mint_with_services`, `mint_with_services_until`, `mint_user_credentials`) and a mandatory field of `DelegationClaims`. `mint_tunnel` takes none and cannot carry one. The full inventory is section 6.3 (21 production sites; 6 can carry a scope). |
| TS11 | P1 | `Scoped` only when the minting context is an agent run (`TurnKind::AgentRun`) whose scope task has a scope. The scope is read once per call, in `dispatch_tool_call`, from the scope task row (`target_scope`, `target_scope_root`); no row or a database error refuses the call (`ToolUnavailable`, text in section 8); an unscoped row or a non-run context needs no read. The capability task's own delegation, service tokens and everything minted for a capability pod are `Unscoped`. |
| TS12 | P1 | Sizes: the scope is checked at start (canonical serialisation at most 2048 bytes, exact). Whatever else a token carries (`creds`, at most 16 service descriptors) is only known per call, so the whole scoped token or delegation is checked at mint: at most 16 KiB encoded, else the mint fails and the call is refused with a model-visible text; a scoped mint never falls back to an unscoped token. |
| TS13 | P1 | Token types: a scoped broker token has `typ: "broker-scoped"` and a `tsc` claim; a scoped delegation has `typ: "delegation-scoped"` and `tsc`. `verify` accepts `broker` only without `tsc` and `broker-scoped` only with it; `verify_tunnel` refuses any `tsc`; `verify_delegation` likewise, and a scoped delegation is only valid in Turn or Task mode. A component that knows only the old types refuses the new ones (wrong type), so an old broker or gateway can never ignore a scope. Amended by `docs/specs/2026-12-25-v2-token-binding.md`: `verify` accepts `typ: "broker"` only without `tsc` and without `jid`; `broker-job` only with `jid` and without `tsc`; `broker-scoped` only with `tsc` and one of two shapes (a Job-held token with `jid`, or the per-call user-credential token of a scoped capability call without `jid`). |
| TS14 | P1 | Shared decision order (both planes, one module), for a request carrying a scoped token: traversal check; token (type, entry named); destination known; hygiene refusal (TS22) when any rule applies; scope name, port and path rules (TS15, TS17); catalog path rules; literal deny-list; credential stamp; resolve; scope address filter on the pinned list (TS16); dial. A request that fails an earlier step never reaches a later one: no secret is read and nothing is resolved for a scope or rule refusal. |
| TS15 | P1 | Name targets: the destination host (canonical, TS18) matches a `host` target when equal, or, for `*.suffix`, when it ends in `.suffix` with at least one more label (the apex does not match); the destination port must be in the target's ports. A name target admits every address its name resolves to (subject to the broker's own deny-list, which stays). |
| TS16 | P1 | Address targets: a `cidr` target admits an address when the address is inside it and the destination port is in the target's ports. It is checked on an IP literal immediately (a Range entry's address, a literal CONNECT) and otherwise on the resolved pinned list: `address::check` and `check_connect` filter their survivor list to admitted addresses before returning it, an empty result is a refusal, and the filtered list is the list dialled. Both planes dial that list; there is no rebinding gap. The broker resolves IPv4 only: IPv6 `cidr` targets are accepted and used only by Part 2. |
| TS17 | P1 | Several matching targets are a union: a request is in scope when any eligible target admits it, and its path rules are evaluated per target (a target without `requests` admits every path); a catalog entry's own `requests` and the scope's must both allow it. A target with `requests` is not eligible for CONNECT (public or tcp) unless it sets `connect: true` (then its rules do not apply: there is no path). Eligible set empty: `out_of_scope`. Eligible but every path rule denies: `path_not_allowed`. |
| TS18 | P1 | Canonicalisation of the destination host, on both planes: one trailing dot stripped; parsed with `url::Host::parse` (lower-case, IDNA to punycode, numeric IPv4 spellings to the address); an IPv4-mapped IPv6 address becomes the IPv4 address; an unparsable host, an empty host or a missing CONNECT port is `out_of_scope`. The CONNECT host comes from the authority. Catalog hosts (Host entries) and service descriptors (`/s/`) are canonicalised the same way before comparison. The Envoy peer address is not a scope input; amended by `docs/specs/2026-12-25-v2-token-binding.md`: it is an authentication input, the broker compares it with the Job's registered pod address, and no decision about targets, ports or paths reads it. |
| TS19 | P1 | Entry kinds: Host and WebSocket entries (static host:port; a literal IP host only matches `cidr` targets); Range entries (the validated address and port against `cidr` targets; names never match); Public path form (`<name>[:port]` of the path) and public or tcp CONNECT (authority); dynamic `/s/` (descriptor host and port, then the scope). Tunnel entries cannot be reached with a scoped token (their verifier requires `typ: "tunnel"`). `Verify` is unaffected (no upstream). |
| TS20 | P1 | A Host entry without `credential_ref` verifies no token, so a request to it is not scope enforced (the workload can omit the header). Accepted and documented; operators who scope tasks give every Host entry a credential or accept that those entries are open to every workload. |
| TS21 | P1 | Catalog rules (draft sections 3 and 4): an optional `requests` block on Host and Public entries, `{allow?: [rule], deny?: [rule]}`, a rule being `{methods: [..], path}`. No block: every path and method as today. Deny wins. `allow` present: an allow-list (a request matching no allow rule is refused). `allow` absent: everything not denied. An empty `allow` or `deny` is a schema error. Methods are `*` alone or upper-case tokens; `HEAD` is not implied by `GET`. Catalog limits: at most 64 rules per list, at most 8 methods, path at most 256 bytes. The block is validated at catalog load with the same parser as a scope's; a bad block fails the load. |
| TS22 | P1 | Matching (draft section 5, decided): the matched path is the request path after entry removal and URL serialisation (dot segments removed), no query, case-sensitive, trailing slash significant (`/a/b` and `/a/b/` differ; `**` covers both), compared segment by segment: `*` is one non-empty segment, `**` zero or more segments of any kind (including the empty segment of a trailing slash), at most two `**` per rule, at most 64 request segments. Rule paths use only `A-Za-z0-9-._~!$&'()+,;=:@` and `/`; `*` and `**` only as whole segments. No regex. |
| TS23 | P1 | Hygiene when any rule applies (the entry has `requests`, or the scope has any target with `requests`): the request is refused `path_not_allowed` if its raw path contains `%2f`, `%5c`, `%2e`, `%00` or `%25` (any hex case), any other `%XX` that decodes to an unreserved character (letter, digit, `-`, `.`, `_` or `~`; hygiene kind `encoded_unreserved`, refused rather than normalised, so `/%61dmin` cannot dodge a rule for `/admin`), a backslash, an empty segment other than a final one (`//`), or more than 64 segments; and `X-HTTP-Method-Override`, `X-HTTP-Method` and `X-Method-Override` are removed from the forwarded request (both planes through `remove_headers`). This is fail closed and identical on both planes. Upstream redirects stay refused, so a redirect cannot route around a rule. |
| TS24 | P1 | Reasons: `out_of_scope` and `path_not_allowed` join `Reason::ALL` (15 values). Both are 403. Bodies: `destination outside the task target scope`; `request not allowed by entry policy` (catalog layer) and `request not allowed by the task target scope` (scope layer). They count as `denied` in `kubeclaw_broker_requests_total`, produce an audit line and an egress event (`dest` is the attempted `host:port`), and map through the Envoy plane's `Deny`. Closed-set consumers: section 10. |
| TS25 | P1 | Audit lines: every line of a scoped token's request carries ` scope_root=<uuid>` after the existing fields (an unscoped line is byte-identical to today's). A `path_not_allowed` line adds ` layer=catalog\|scope method=<M> rule=<id>` with `rule` one of `deny:<n>` (the index in the canonical list), `allow-miss`, `hygiene:<kind>`. The path is never logged and never reaches an egress event (a path can carry a secret, for example a bot token in a Host entry's URL); this replaces the draft's "carrying method and path". |
| TS26 | P1 | Guard payload: `on_tool_call` arguments gain `task_id` (the scope root, a UUID string) and `target_scope` (the canonical scope), both present or both absent, present only for a call made inside a scoped run or a nested gateway call under a scoped delegation. The schema gains both optional properties with a both-or-neither rule. |
| TS27 | P1 | Run view: the gateway run view (`view_json`, so the start answer, the read route and list items) gains `target_scope`: the canonical scope or `null`. `ChildRun` reads it from the child task row. The run's operator-facing trail is the start audit row (`target scope set: <n> targets, <sha256 prefix>`), the egress events (their `agent_run_id` names the run) and the broker's `scope_root` audit field. |
| TS28 | P1 | A scoped call whose pod would carry an operator egress profile (`egress_for` returns a profile: a registry tool or a `network: profile` sandbox) is refused with a model-visible text unless Part 2 is enabled (TS32). With `KUBECLAW_TASK_NETWORK_POLICIES` on, a scoped run may use registry tools with a profile, per-call profile sandboxes and task-scoped warm profile sandboxes (TS34). A scoped run's call to a conversation-scoped warm sandbox whose network is `profile` is refused in both gate states: its pod is shared with other work and cannot carry the task's scope. Per-call sandboxes and tools without a profile are unaffected (broker-only network, scoped token). |
| TS29 | P1 | Errors of the start API (section 6.2): 400 `target_scope_invalid`, 400 `target_scope_required`, 409 `target_scope_conflict`, 409 `target_scope_too_late`. Each is a `Reason` of the gateway error module with the standard `<code>: <text>` message and a deny audit row; none is retryable except by changing the request. |
| TS30 | P1 | Metrics (section 8): broker `kubeclaw_broker_scope_refusals_total{reason,layer}`; coordinator `kubeclaw_target_scope_starts_total{outcome}` and `kubeclaw_scoped_calls_refused_total{reason}`. |
| TS31 | P1 | Rollout: broker first, then a full stop of the coordinators (section 12). A catalog with `requests` is only written after every broker runs the new image. |
| TS32 | P2 | `KUBECLAW_TASK_NETWORK_POLICIES` (`true\|false`, default `false`) gates Part 2. Off, TS28's refusal stands. On, the coordinator may create and delete NetworkPolicies named `kc-task-*` in the jobs namespace. Startup with it on requires `KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS` (TS33) and refuses to start without it. |
| TS33 | P2 | Deny ranges: the operator lists the cluster's pod, service, node and API-server CIDRs in `KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS`; built-in always-denied ranges are `169.254.0.0/16`, `127.0.0.0/8`, `0.0.0.0/8`, `::1/128`, `fe80::/10` and `fd00:ec2::254/128`. With the gate on, at run start a `cidr` target equal to or inside a deny range is refused 400 `target_scope_invalid`; a deny range strictly inside a target is accepted and emitted as an `except` of that target's `ipBlock` (only same-family ranges strictly inside the target are emitted, so the API never rejects the policy). A deny range equal to a target is refused: at call time (TS37) as at start, with the section 8 "no longer fits" text. The broker's own deny-list is unchanged. With the gate off no deny range is checked at start. |
| TS34 | P2 | Label replacement: a pod started for a scoped task in `network: profile` mode (a registry tool with a profile, a per-call sandbox, a warm or task pod) does not get `kubeclaw.io/egress-profile`; it gets `kubeclaw.io/task-scope=<root>` (and, for a profile with `dns: cluster`, `kubeclaw.io/task-scope-dns=cluster`). Union semantics make this necessary: a policy cannot narrow a pod another policy already allows. It keeps `kubeclaw.io/workload: "true"`, so the base policy still allows exactly the broker and `restricted-dns`. A scoped pod therefore does not get the operator profile policy's own allowances: only the scope's `cidr` targets, the broker and DNS remain (intended). Profile features other than egress (cluster DNS, ICMP sysctl, `NET_RAW`) are kept. Broker-mode and `none`-mode pods are unchanged. |
| TS35 | P2 | The policy `kc-task-<root>`: labels `app.kubernetes.io/managed-by=kubeclaw`, `kubeclaw.io/task-scope=<root>`, `kubeclaw.io/task-scope-policy=egress`; annotation `kubeclaw.io/scope-hash`; `podSelector` the task-scope label; `policyTypes: [Egress]`; one egress rule per `cidr` target (an `ipBlock` with the target's `except` list, TCP, the target's ports as `port` or `port`+`endPort`). A scope with no `cidr` target (a host-only scope) builds no main policy: its pod carries the label and has the broker only, with no error. |
| TS36 | P2 | The DNS policy `kc-task-<root>-dns` (`kubeclaw.io/task-scope-policy=dns`): selects `kubeclaw.io/task-scope=<root>` and `kubeclaw.io/task-scope-dns=cluster`; one rule to the `kube-dns` pods (`k8s-app=kube-dns`) of the `kube-system` namespace, port 53 UDP and TCP; not subject to the deny `except` list. Created only when a pod needing it starts. A host-only scope with a `dns: cluster` profile still gets this policy, so that pod has cluster DNS although it has no main policy; this is an accepted residual risk (cluster DNS is a possible tunnelling path). A rebuild reads the dns flag from the existing policy's `kubeclaw.io/task-scope-policy` label (`dns` rebuilds the DNS policy, `egress` the main policy). |
| TS37 | P2 | Creation: before the first profile pod of a root starts, the builder re-validates the scope against the CURRENT deny ranges (a now-invalid target is a create failure: the tool start fails with the text of section 8 and no pod starts), then creates each policy; `201` is done; `409` reads the existing object and compares `kubeclaw.io/scope-hash` (the SHA-256 of the canonical scope, the sorted deny ranges and a format version): equal is done, different is deleted and created again. A create failure fails that start. A per-process cache of ensured `(root, hash)` pairs (60 s) avoids repeating the call for every pod. |
| TS38 | P2 | The policy sweep runs from `task_tick`, leader only, at most every 30 s, bounded and panic-caught, through new `JobRunner` methods (list, ensure, delete; the fake records them, the disabled runner answers unavailable). It lists policies labelled `managed-by=kubeclaw` with the task-scope label; for each root it keeps the policies while any task row with that `target_scope_root` is running, deletes them otherwise (a root that ended, was deleted or never had a row, covering crashes and row deletion), and replaces a policy whose hash differs from the one rebuilt now (a target the current deny ranges no longer allow deletes it instead). The sweep never creates a new policy; the one exception is the same-named replacement (delete then create) of an existing policy whose root task is still running. The pod's dns flag for a rebuild is read from the existing policy's `kubeclaw.io/task-scope-policy` label (TS36). Replacement is delete then create: in the gap the pods have the base policy only (broker only), which is safe. |
| TS39 | P2 | RBAC and install: a component `deploy/components/task-network-policies` with a Role granting `networkpolicies` `get`, `list`, `create`, `delete` in the jobs namespace and its binding; at startup with the gate on the coordinator logs a `SelfSubjectAccessReview` result for it, like the warm-sandbox component. RBAC cannot restrict `create` by name, so the `kc-task-*` restriction is in code only: a compromised coordinator could create or delete any NetworkPolicy of the namespace. Stated plainly in the component and INSTALL; an optional ValidatingAdmissionPolicy that limits the coordinator account to `kc-task-*` names is shipped as a reference manifest, not included by default. Without the component a start fails `403` and is refused with the section 8 text. |
| TS40 | P2 | CNI requirement: the cluster's CNI must enforce `ipBlock` egress with `except` and `endPort`. Documented with a manual canary procedure (a profile pod in a scoped task cannot connect to an address outside the scope); the cluster e2e does the same where the CNI enforces. Operator profile policies must select only `kubeclaw.io/egress-profile`, never the workload label alone. |
| TS41 | P2 | Failure directions, all safe: a missing, slow or replaced policy means the pods have the broker and `restricted-dns` only; a create failure refuses the start; a hash mismatch is replaced by the sweep. A policy outliving its engagement by up to one sweep interval is harmless (no pod carries the label). |
| TS42 | P2 | Warm and task pods get the label at creation (`WarmPodSpec` carries the call's `ScopeClaim` rather than `scope_root: Option<Uuid>`; the root comes from the claim, and the runner needs the claim's scope to build the policy); a warm pod's task is the scope task, which for a capability-started run is the root's own task row or a copy of it, so a pod and its policy share a root. A task pod created before a scope existed cannot occur (TS6 refuses a scope after the first run). |
| TS43 | P2 | Accepted limits of the policy: TCP only (no UDP or ICMP to targets), IPv4 and IPv6 ranges but no names, no per-task port or CIDR change after the scope is set, and `ping: true` profiles keep the sysctl but get no ICMP allowance. |

## 5. Schema: migration `0125_task_target_scope.sql`

```sql
-- docs/specs/2026-12-24-v2-task-target-scope.md TS4, TS6, TS8: the target scope of an engagement, set once on a capability task and copied to the tasks started under a scoped run.
-- target_scope: the canonical scope {"targets": [...]} (at most 16 targets, 2048 bytes); target_scope_root: the capability task the scope was first set on. Both set or both null.
ALTER TABLE task ADD COLUMN target_scope JSONB NULL;
ALTER TABLE task ADD COLUMN target_scope_root UUID NULL;
ALTER TABLE task ADD CONSTRAINT task_target_scope_shape CHECK (
    (target_scope IS NULL AND target_scope_root IS NULL)
    OR (target_scope IS NOT NULL AND target_scope_root IS NOT NULL
        AND jsonb_typeof(target_scope) = 'object'
        AND jsonb_typeof(target_scope -> 'targets') = 'array'
        AND jsonb_array_length(target_scope -> 'targets') BETWEEN 1 AND 16
        AND octet_length(target_scope::text) <= 2048));
CREATE INDEX task_target_scope_root_idx ON task (target_scope_root) WHERE target_scope_root IS NOT NULL;

-- A scope never changes once set, and is only ever first set on the task that becomes its root. A copy is written by INSERT (from the row the insert names), never by UPDATE.
CREATE OR REPLACE FUNCTION task_target_scope_immutable() RETURNS trigger AS $$
BEGIN
  IF OLD.target_scope IS NOT NULL THEN
    RAISE EXCEPTION 'task.target_scope is immutable once set' USING ERRCODE = '23514';
  END IF;
  IF NEW.target_scope IS NOT NULL AND NEW.target_scope_root IS DISTINCT FROM OLD.id THEN
    RAISE EXCEPTION 'a target scope is first set on its root task' USING ERRCODE = '23514';
  END IF;
  RETURN NEW;
END $$ LANGUAGE plpgsql;

CREATE TRIGGER task_target_scope_immutable BEFORE UPDATE OF target_scope, target_scope_root ON task
  FOR EACH ROW
  WHEN (OLD.target_scope IS NOT NULL OR OLD.target_scope_root IS NOT NULL
        OR NEW.target_scope IS NOT NULL OR NEW.target_scope_root IS NOT NULL)
  EXECUTE FUNCTION task_target_scope_immutable();

COMMENT ON COLUMN task.target_scope IS 'canonical target scope of the engagement; null = unscoped; immutable once set';
COMMENT ON COLUMN task.target_scope_root IS 'the capability task the scope was first set on; names the per-task NetworkPolicy';
```

- Both columns are nullable with no default (catalog-only change); the CHECK scans the table once and the index is built over zero rows with a non-null root. Like every migration it is a full stop in active mode (`release_gate.rs`).
- The trigger is column-listed and has a `WHEN` clause, so the status, progress and nested-call updates that dominate `task` writes never fire it. An UPDATE that sets the same value on a scoped row fires it and is refused too: the store never re-sets a scope.
- The set path is `UPDATE task SET target_scope = $2, target_scope_root = id WHERE id = $1 AND target_scope IS NULL` in the start transaction (TS6); the copy path is the `INSERT` subselect (TS8), which the trigger does not see.
- Old replicas select explicit column lists and ignore the columns; their inserts leave both null, which is an unscoped task, so an old replica must never run beside a new one (full stop, section 12).
- E2E gate map: `crates/store/migrations/0125* @full`.

## 6. Flows

### 6.1 The scope document and its validation (TS1 to TS3, TS29)

```json
{"targets": [
  {"host": "app.example.com", "ports": [443, "8000-8100"],
   "requests": {"allow": [{"methods": ["GET", "HEAD"], "path": "/api/**"}], "deny": [{"methods": ["*"], "path": "/api/admin/**"}]}},
  {"host": "*.staging.example.com"},
  {"cidr": "10.20.30.0/24", "ports": [22, 80, 443]},
  {"host": "tunnel.example.com", "ports": [443], "requests": {"deny": [{"methods": ["DELETE"], "path": "/**"}]}, "connect": true}
]}
```

The one implementation is `crates/broker/src/scope.rs` (types `TargetScope`, `Target`, `PortSpec`, `RequestRules`, `ScopeClaim`; `TargetScope::parse(&Value) -> Result<TargetScope, ScopeError>`; `canonical_json`). The gateway body check, the store, the token and the policy builder all use it; the store sees only JSON.

Validation order and the exact `target_scope_invalid` texts (each message is `target_scope_invalid: <text>`; `<i>` is the 1-based target index, `<j>` the rule index):
- not an object with exactly the member `targets`: `target_scope must be an object with only the member targets`
- `targets` not an array of 1 to 16: `targets must be an array of 1 to 16 targets`
- not an object: `target <i> must be an object`; unknown member (name cut to 32 characters): `target <i> has an unknown member <name>`
- host and cidr: `target <i> needs exactly one of host and cidr`
- host: `target <i> host must be a DNS name or *.<suffix> with at least two labels after the *.`; an IP literal host: `target <i> host must be a name; use cidr for an address`
- cidr: `target <i> cidr is not a valid IPv4 or IPv6 network`; host bits: `target <i> cidr must be a network address (host bits zero)`; width: `target <i> cidr is wider than the allowed floor (IPv4 /8, IPv6 /32)`
- ports: `target <i> ports must be 1 to 8 entries`; `target <i> ports entries must be integers from 1 to 65535 or "a-b" ranges with a < b`
- requests: `target <i> requests must be an object with allow and/or deny, each a non-empty list`; a rule that is not an object or has unknown members: `target <i> request rule <j> must be {methods, path}`; `target <i> request rule <j> methods must be 1 to 4 upper-case method tokens, or * alone`; `target <i> request rule <j> path must start with / and use at most 96 bytes of the allowed characters`; `target <i> request rule <j> path must not contain ., .. or empty segments` (only the final segment may be empty, a trailing slash); `target <i> request rule <j> may use * and ** only as whole path segments, ** at most twice`
- connect: `target <i> connect must be a boolean` and `target <i> connect only applies to a target with requests`
- totals: `the scope has <n> request rules, at most 32 are allowed`; `target <i> repeats target <j>`; `the target scope is <n> bytes, at most 2048 are allowed`
- with the gate on (TS33): `cidr target <cidr> lies inside a range the operator keeps out of task scopes` (it names the target, not a position: the check walks the canonical order)

Deny ranges are applied in the gateway run handler, right after body validation (it holds the configuration); everything else is pure and runs in `validate_run_body` before any database work. A scope refused here is audited and answers 400 without touching the task.

### 6.2 The run start and the inheritance choke point (TS5 to TS9, TS27, TS29)

`validate_run_body` removes `target_scope` from the map before it calls `parse_args` (so `run_agent` still refuses it as an unexpected argument), refuses it with `background: false`, parses it and puts the result in `RunBody.target_scope`. `agent_runs_bg::start` adds `scope_required` (the entry's `scoped`) and the scope to `BackgroundRunRequest`. The gateway run handler validates deny ranges (gate on) right after body validation, and the launcher then calls the store with `ParentLink.scope`:

```rust
pub enum ScopeStart<'a> { Inherit { required: bool }, Set(&'a TargetScope) }
```

Inside `lock_parent`, right after the parent row is locked and re-checked (step c) and before the child count (step d): read `target_scope` of the locked row (it joins `PARENT_STATE_SQL`), then apply TS6 (`TargetScopeRequired`, `TargetScopeTooLate` via `EXISTS (SELECT 1 FROM task WHERE parent_task_id = $1 AND source = 'agent')`, `TargetScopeConflict` by comparing canonical `serde_json::Value`s, never bytes). `precheck_parent` mirrors them read-only so a doomed start spends no quota. `CreateOutcome` gains the three variants; `BackgroundRunOutcome`, `answer` and the gateway `Reason` enum gain matching ones. The child insert then runs with `scope_from = Some(parent id)`, so it copies the (possibly just set) scope in the same transaction. The parent of a capability-started run is a capability task (no `parent_task_id`): either one the capability itself started, whose own row is the root, or a scoped copy created by a scoped run, whose `target_scope_root` is an ancestor. The copy preserves that root; the first-set `UPDATE` only runs when the parent is unscoped, and the code requires `scope_from` to name the parent.

The other four constructors pass `scope_from: ctx.scope_task()` (model-started run, job task, capability task) or `None` (API-key run). A capability task started by a tool call inside a scoped run therefore carries the original root; when that task later starts runs its scope is already set, so a body scope must equal it or be absent.

Texts (400 and 409, `invalid_request_error`, message `<code>: <text>`):
- `target_scope_required: this capability's runs need a target_scope and the task has none`
- `target_scope_conflict: the task already has a different target scope; send the same scope or none`
- `target_scope_too_late: the task already started a run without a target scope; a scope cannot be added now`

Run view and echo (TS27): `"target_scope": null` or `{"task_id": "<root>", "targets": [...]}` in `view_json`; the 202 answer, a replay (200), the read route and list items all carry it. The start audit writes one `allow` row `target scope set: <n> targets, <12 hex of the sha256 of the canonical scope>` when a scope is set.

### 6.3 The `ScopeClaim` mint choke point and the full inventory (TS10 to TS13)

```rust
pub enum ScopeClaim { Unscoped, Scoped { root: Uuid, scope: Arc<TargetScope> } }
```

Every `KeyRing` broker mint and `DelegationClaims` takes it explicitly; there is no `Default`. `Scoped` selects `typ: "broker-scoped"` / `"delegation-scoped"` and the `tsc` claim, `Unscoped` the old types. `ToolInvocation` gains `scope: ScopeClaim` (not serialised; the one place the deserialiser may name `Unscoped`, pinned by a test), set from the per-call lookup of TS11; `WarmPodSpec` carries the call's `ScopeClaim` (Part 2, TS42). Production mint sites (found by `grep` for the mint methods outside tests; the test `mint_inventory_is_pinned` scans the sources and fails on any site not in this table):

| # | Site | Mints | Class |
|---|---|---|---|
| 1 | `jobs/k8s/foreground.rs` | `mint_with_services` for a registry or sandbox Job | Scoped from `inv.scope` |
| 2 | `jobs/k8s/background.rs` | `mint_with_services` for a background Job | Scoped from `inv.scope` |
| 3 | `turn/mod.rs` `capability_user_credentials_coded` | `mint_user_credentials` for a capability call | Scoped from the call's scope |
| 4 | `turn/delegation.rs` `turn_delegation` | delegation for a callee of a turn or run | Scoped from the call's scope |
| 5 | `turn/delegation.rs` `job_task_delegation` | delegation of a background tool Job | Scoped from the call's scope |
| 6 | `gateway/mcp.rs` `mint_child` | child delegation of a nested call | Inherits the parent claims' scope |
| 7 | `turn/delegation.rs` `service_delegation` | a guard's service delegation | Unscoped (service mode) |
| 8 | `gateway/tasks.rs` (`delegation_run`) | the capability task's own delegation | Unscoped (capability task, TS11) |
| 9 | `gateway/exchange.rs` `mint_broker_token` | workload-identity broker token of a capability pod | Unscoped (capability pod egress) |
| 10 | `gateway/exchange.rs` (`run`) | the exchanged service delegation | Unscoped (service mode) |
| 11 | `admin/service_token_routes.rs` `mint` | an admin-minted service delegation | Unscoped |
| 12 | `admin/channel_token_routes.rs` `mint_for_entries` (brokered) | channel broker token | Unscoped |
| 13 | `admin/channel_token_routes.rs` `mint_for_entries` (local) | `mint_tunnel`, no claim parameter | Unscoped by construction |
| 14 | `capability/mcp.rs` (upstream route) | broker token for a call to a capability behind the broker | Unscoped (the capability is the operator's destination, not a task target) |
| 15 | `auth/signed_webhook.rs` | `/verify` call | Unscoped |
| 16 | `auth/matrix.rs` | Matrix event verification | Unscoped |
| 17 | `llm/upstream.rs` | model provider call | Unscoped |
| 18 | `llm/openai_chat.rs` | chat provider call | Unscoped |
| 19 | `llm/audio.rs` | speech and transcription | Unscoped |
| 20 | `llm/anthropic.rs` | model provider call | Unscoped |
| 21 | `bin/kubeclaw-coordinator.rs` (`mint-workload-token`) | offline operator CLI | Unscoped |

That is 21 sites: 6 can carry a scope (1 to 6), 15 are unscoped. Not covered, and not `Claims` or `DelegationClaims`: capability identity tokens (`mint_identity*`, probe, the capability life-management calls, task events, principal claims), peer, egress-report and secret-admin tokens; each has its own `typ` and no verifier that accepts a broker token.

Plumbing: `dispatch_tool_call` resolves the call's `ScopeClaim` once (`scope_claim_for(deps, ctx)`: non-run context `Unscoped` with no read; a run without a scope task or whose row is unscoped `Unscoped`; otherwise `Scoped` from the row; a missing row or a database error is `Err`, and the call is refused before the guards run). The claim is carried in the call environment to sites 1 to 5; site 6 reads it from the verified parent claims. Nothing re-reads the database per mint.

What a scoped delegation is for: no broker decision reads a delegation. Its scope keeps a scoped lineage scoped through `mint_child` and gives nested guards their payload (TS26). The enforcement point is the scoped broker token of sites 1 to 3.

### 6.4 Token encoding, types and size (TS12, TS13)

`Claims` gains `tsc: Option<TaskScopeClaim>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`), the same field on the delegation wire struct. `TaskScopeClaim` is the canonical scope serialised with an added `root`: `{"root": "<uuid>", "targets": [...]}`, no whitespace, member order fixed by the struct, at most 2048 bytes for the scope part (checked at start; the claim re-checks). It is the canonical JSON as stored, not a compact re-encoding, so the stored value, the token and the policy hash agree.

Verification (`KeyRing::verify`): decode, then `typ == "broker"` requires `tsc` absent, `typ == "broker-scoped"` requires it present and structurally valid (`TargetScope::parse` of its targets, size, root a UUID), any other `typ` fails as today. `verify_tunnel` fails on a present `tsc`. `verify_delegation_with_exp` accepts `delegation` (no `tsc`) and `delegation-scoped` (`tsc`, Turn or Task mode only; `check_delegation_shape` enforces it at mint and verify). The metrics reason of a refused scoped token on an old component is `wrong_type`.

Size: the whole encoded token or delegation of a scoped mint is at most 16 KiB (`SCOPED_TOKEN_MAX_BYTES`), checked after signing; over it, the mint returns an error, the caller fails the one call with the model-visible text of section 8 and logs the size. The start-time check covers the part the caller controls; `creds` and service descriptors are bounded only per call, so a start-time worst case is not computed.

### 6.5 Broker matching (TS14 to TS20)

The scope is read by `decision/token.rs`: `verify_capability` returns `(Claims, ScopeView)` where `ScopeView` is `Unscoped` or a borrowed canonical scope with its root; the callers keep it beside the `Actor` (`Actor` gains `scope_root`, empty for unscoped, for the audit lines). The methods below live in `crates/broker/src/decision/scope.rs`.

`ScopeView::eligible(host, port, kind) -> Eligible`: `by_name` (name targets matching host and port, TS15), `by_cidr` (CIDR targets whose ports contain `port`, an unfiltered candidate list) and, for CONNECT, the exclusion of targets with `requests` and no `connect: true`. `Eligible::path_verdict(method, path) -> PathVerdict` evaluates each eligible target's rules (a target without `requests` allows) and returns the targets that allow.

Per mode, in the decision order of TS14:

| Mode | Destination known as | Name phase (before secret and resolve) | Address phase (on the pinned list) |
|---|---|---|---|
| Host or WebSocket entry | catalog `host:port` | name targets, then path rules of the matching targets; no eligible target and no `cidr` target for the port: `out_of_scope` | a literal host: CIDR check now; a name: filter the list to addresses of allowing CIDR targets unless an allowing name target matched |
| Range entry | validated IPv4 and port | none (names never match) | CIDR check on the literal now |
| Public path form | `<name>[:port]` of the path (default 443), canonicalised | as Host | as Host, inside `address::check` |
| Dynamic `/s/` | descriptor host and port, canonicalised | as Host | as Host, inside `address::check` |
| Public or tcp CONNECT | authority host and port, canonicalised | name targets and CIDR literal; targets with `requests` need `connect: true` | `check_connect` filters candidates by the scope before `pick_connect_dial` picks |
| Tunnel, Verify | not reachable with a scoped token (Tunnel) or no upstream (Verify) | n/a | n/a |

Address phase for names, exactly: let `A` be the survivors of the existing deny filter; if an allowing name target matched, the list is `A`; otherwise it is the addresses of `A` inside some allowing CIDR target (port ok); an empty list is `path_not_allowed` if some address of `A` lies in a CIDR target whose path rules denied, else `out_of_scope`; the dial list is exactly the filtered list. A request whose destination matches no name target and no CIDR target by port is `out_of_scope` before any resolution; a request that matches only CIDR targets by port resolves, then filters.

Allowed and refused requests share one entry in `kubeclaw_broker_requests_total`; the refusal audit line, egress event and the scope metric are written by `decision/scope.rs` through one function so no site forgets one.

### 6.6 Catalog path rules (TS21 to TS25)

`crates/proto/schemas/catalog.schema.json` gains, on the Host and Public arms only:

```json
"requests": {
  "type": "object", "additionalProperties": false,
  "anyOf": [ { "required": ["allow"] }, { "required": ["deny"] } ],
  "properties": {
    "allow": { "type": "array", "minItems": 1, "maxItems": 64, "items": { "$ref": "#/$defs/request_rule" } },
    "deny":  { "type": "array", "minItems": 1, "maxItems": 64, "items": { "$ref": "#/$defs/request_rule" } }
  }
}
```

with `request_rule` `{methods: 1..8 of "*" | ^[A-Z][A-Z0-9_-]{0,15}$, path: string}` (the path grammar and byte limit are checked by the shared parser, which the catalog loader calls after the schema). `CatalogEntry.requests: Option<RequestRules>` (default `None`); a Range, Tunnel, Tcp or Verify entry with `requests` fails the schema. The broker refuses to start on a catalog whose rules fail the parser; an old broker refuses a catalog that has the member (`additionalProperties: false`), so the catalog is changed only after every broker is upgraded.

Evaluation (`decision/requests.rs`, pure): `allowed(rules, method, path)` is `!deny_hit && (allow.is_none() || allow_hit)`. A rule's methods match the method exactly or `*`. The segment matcher is a bounded dynamic program over (rule segments, request segments), at most 64 by 8 steps per rule with at most two `**`. It runs on the serialised path (TS22) after the hygiene refusals (TS23) and before the literal deny-list check, the stamp and the resolve. The same function evaluates catalog rules (layer `catalog`) and each eligible scope target's rules (layer `scope`); a request needs the catalog layer to allow it and some eligible target to allow it.

A Public entry with `requests` is path-mode only: a CONNECT has no path for a rule to read, so such an entry is never a CONNECT candidate, for scoped and unscoped tokens alike (a Tcp entry has no catalog rules).

Why these hygiene choices: both planes see the raw path, so an encoded separator, a backslash, a doubled slash or a double-encoded `%25` could make the rule's reading and the upstream's differ; refusing them whenever a rule applies fails closed with identical results on both planes. Method override headers are removed from the forwarded request; a query-borne override (`?_method=DELETE`) is not matched (accepted, section 12).

### 6.7 Reasons and where they appear (TS24, TS25)

- `out_of_scope`: the destination is not admitted by any eligible target (TS15 to TS19), or its host cannot be canonicalised, or the filtered address list is empty with no path-rule denial.
- `path_not_allowed`: a catalog rule or every eligible scope target's rules refused the method and path, or a hygiene refusal (TS23). `layer` and `rule` are in the audit line only.
- Surfaces: the response (403 and the bodies of TS24; on Envoy the `Deny` of the shared module through the ordinary check response); the broker audit line (TS25); the egress event (`entry`, `dest` = `host:port`, `reason`), whose workload attribution gives the run (`agent_run_id`) and, for a background Job, its task id through the existing registration; `Reason::ALL` and `as_str`; the coordinator phrase table (`destination outside the task's target scope`, `request not allowed by path rules`); `docs/openapi.json` and ADMIN-API (the reason enumerations); `docs/channel-adapter-guide.md` and the `channel.proto` comment (the denied-summary reasons); the conformance cases of section 11.
- The model sees a refusal the way it sees any broker refusal: the tool's own error output. A denied-egress summary attached to a tool error uses the phrase table.

### 6.8 Guard payload (TS26)

`ToolCallRequest` gains `scope: Option<&ScopeClaim>`; `tool_call_args_for` adds `task_id` and `target_scope` when it is `Scoped`. The turn path takes the claim of TS11 (resolved before the guards run); the `/mcp` gateway path takes it from the verified delegation claims. `hook-on-tool-call-args.schema.json` gains the two optional properties and a both-or-neither rule. Guards that parse the payload strictly must accept the two members; they appear only in scoped runs.

### 6.9 The per-task NetworkPolicy (Part 2, TS32 to TS43)

Selection and labels. `egress_for` is replaced at its three call sites (foreground, background, `warm_start`) by `egress_for_scope(tool, &scope)`, returning one of: no profile; the profile as today (unscoped call); a scoped profile (`root`, `dns_cluster`) after the policies are ensured; or a refusal (gate off, TS28; policy create failure; now-invalid target). With the gate on, a scoped run may use registry tools with a profile, per-call profile sandboxes and task-scoped warm profile sandboxes; conversation-scoped warm profile sandboxes stay refused in both gate states. `build_job_spec_with` and `build_warm_pod` take the result: a scoped profile sets `kubeclaw.io/task-scope=<root>` and, for `dns: cluster`, `kubeclaw.io/task-scope-dns=cluster` instead of `kubeclaw.io/egress-profile`; nothing else in the pod spec changes (cluster DNS policy, ICMP sysctl, `NET_RAW` follow the profile). The pod annotation naming the Job for the flow reader is unchanged.

Main policy `kc-task-<root>` (TS35), for the scope above with a deny range `10.20.30.128/25` and the root `R`:

```yaml
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: kc-task-R
  labels: {app.kubernetes.io/managed-by: kubeclaw, kubeclaw.io/task-scope: R, kubeclaw.io/task-scope-policy: egress}
  annotations: {kubeclaw.io/scope-hash: "<sha256 hex>"}
spec:
  podSelector: {matchLabels: {kubeclaw.io/task-scope: R}}
  policyTypes: [Egress]
  egress:
    - to: [{ipBlock: {cidr: 10.20.30.0/24, except: [10.20.30.128/25]}}]
      ports: [{protocol: TCP, port: 22}, {protocol: TCP, port: 80}, {protocol: TCP, port: 443}]
```

Ports of a range entry use `port` plus `endPort`. The builder (`crates/coordinator/src/jobs/k8s/scope_policy.rs`, pure, unit tested) returns the policies from the scope, the deny ranges and the dns flag; it refuses a target inside a deny range (TS33), emits only strictly contained same-family deny ranges as `except`, and never emits an empty rule list. A host-only scope builds no main policy and its pod is broker-only; a `dns: cluster` profile still gets the DNS policy (accepted residual risk, TS36). A scoped pod does not get the operator profile policy's own allowances (TS34).

Creation and removal (TS37, TS38): ensure before the Job is created (create, 409, hash compare, replace), cached 60 s per process; the sweep (`task/scope_policy_sweep.rs`, modelled on `warm_sweep.rs`: leader only, every 30 s, 25 s budget, panic caught) lists, keeps while `SELECT 1 FROM task WHERE target_scope_root = $1 AND status = 'running'` finds a row (the index of section 5), deletes otherwise, and replaces on a hash difference (never creating a policy otherwise, TS38; the dns flag of a rebuild comes from the existing policy's `task-scope-policy` label). Start of the process runs one sweep immediately. No two replicas ever delete concurrently (leader only), and a create racing a delete at the end of an engagement leaves at most a policy the next sweep removes.

Operator documentation: the deny ranges are required input (pod, service and node CIDRs and the API server), an install without them cannot enable the gate; the operator's profile policies must select only the profile label; the CNI requirement and canary (TS40); the accepted limits (TS43); the RBAC component and the admission-policy reference (TS39). The text "KubeClaw never writes a NetworkPolicy" in `crates/coordinator/src/egress.rs` and the egress-profile documents is amended: it holds except for `kc-task-*` policies when the gate is on.

## 7. Config table, validation and install

| Variable | Default | Range | Parser | Config field | Read by |
|---|---|---|---|---|---|
| `KUBECLAW_TASK_NETWORK_POLICIES` | `false` | `true\|false` | `parse_true_false` | `task_network_policies: bool` | `TurnControl` (`egress_for_scope`, the gateway run handler's deny-range check), the policy sweep, startup |
| `KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS` | unset | comma-separated IPv4 or IPv6 CIDRs, at most 64, each a network address | `parse_cidr_list` | `task_network_policy_deny_cidrs: Vec<IpNet>` | the policy builder, the gateway run handler |

Both appear in the env-name list of `config.rs` (the docs env test) and the debug output only where the neighbouring fields do. The deny list is parsed on every start (a malformed value is a startup error naming the variable) and used only with the gate on; the gate on with the list unset or empty is a startup error (`KUBECLAW_TASK_NETWORK_POLICIES=true needs KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS`). The built-in always-denied ranges are added to the parsed list. There is no variable for Part 1: the scope is set per run by the capability, enforced whenever a token carries it, and `scoped: true` is the operator's per-capability guarantee.

Manifest schema (`manifest-capability.schema.json`, `uses.agents` object arm): `"scoped": { "type": "boolean" }` and `anyOf` gains `{ "required": ["scoped"] }`; `ScopedAgentUse.scoped: bool` with `skip_serializing_if` false; `AgentUse::scoped()`; `uses_name_errors` text `uses.agents object entries must set tools, approvals: true, scoped: true or a combination`. `docs/openapi.json` is regenerated (the manifest components, the reason enumerations).

Install: `deploy/components/task-network-policies/` (kustomization, `rbac.yaml` Role and RoleBinding, the reference admission policy as a commented example), with the "KubeClaw writes `kc-task-*` policies" statement, the ACCEPTED RISK paragraph of TS39 and the least-privilege flow (the cluster admin applies the Role through the admin bootstrap, which holds `escalate`; the deployer role gains the new Role's name in its `resourceNames` read rule and no `networkpolicies` verbs). A ratchet test keeps the component in the render tests (`install_render`).

## 8. Metrics and exact texts

Metrics
- `kubeclaw_broker_scope_refusals_total{reason,layer}`: one per refusal of TS24; `reason` is `out_of_scope` or `path_not_allowed`, `layer` is `scope` or `catalog`. Listed in `metrics::render_all` and its test. `kubeclaw_broker_requests_total` counts the same requests as `denied`.
- `kubeclaw_target_scope_starts_total{outcome}`: `set`, `inherited`, `unscoped`, `invalid`, `required`, `conflict`, `too_late`.
- `kubeclaw_scoped_calls_refused_total{reason}`: `lookup_failed`, `profile_pod`, `conversation_pod`, `mint_oversize`, `policy_failed`, `target_denied`.
- Part 2: `kubeclaw_task_network_policy_ops_total{op,outcome}` (`create`, `delete`, `replace`, `list`; `ok`, `exists`, `error`) and the gauge `kubeclaw_task_network_policies_active` (per process, whichever swept last, like the warm gauge).

Model-visible
- `This task's target scope could not be checked, so the call was not started.` (lookup failed)
- `The task's credentials are too large to issue, so the call was not started.` (mint oversize)
- `This tool needs network access outside the broker, which a task with a target scope may not have on this install; it was not started.` (TS28, gate off)
- `This sandbox is shared with other work and cannot be used in a task with a target scope; it was not started.` (TS28)
- `The task's network rules could not be applied, so the tool was not started.` (policy create failed or the RBAC is missing)
- `The task's target scope no longer fits the operator's network rules; the tool was not started.` (TS37 re-validation)
- Broker bodies: `destination outside the task target scope`; `request not allowed by entry policy`; `request not allowed by the task target scope`.

Engine- and admin-visible
- The four start errors of 6.2 and the validation texts of 6.1.
- The run view member `target_scope`; the guard payload members `task_id` and `target_scope`.
- Audit lines of TS25; the start audit row `target scope set: <n> targets, <12 hex>`.

## 9. Amendments to the earlier specs (one cross-reference line each)

- `docs/specs/2026-10-26-v2-egress-profiles.md` (P2, "KubeClaw never writes a NetworkPolicy"): with `KUBECLAW_TASK_NETWORK_POLICIES` on, it writes `kc-task-*` policies for scoped tasks; a scoped task's profile pods carry the task-scope label instead of the profile label.
- `docs/specs/2026-12-19-v2-envoy-egress.md` (decision module, Reason set): the module gains the scope and path-rule steps (TS14); `Reason` has 15 values.
- `docs/specs/2026-12-20-v2-egress-path-rules-draft.md`: sections 1 to 5 are built here as decided in TS21 to TS25 (no path in logs or events, dynamic-service rules and the manifest scopes of section 6a deferred); the draft stays as the record.
- `docs/specs/2026-12-22-v2-capability-background-runs.md` (the start body and the run view): `target_scope` in the body and the view, three more refusals, `scoped` in `uses.agents`.
- `docs/specs/2026-12-27-v2-scoped-egress-bound.md` (TS33, TS34): with the gate on a `cidr` target must also lie inside the operator's allow-list, and a scoped run is offered a capability tool only when its profile names it exactly.

## 10. Docs to change

- `docs/capability-author-guide.md`: the background-run start body (`target_scope`, its limits and error codes, "set once, shared by the task's runs, cannot be added after an unscoped run"); the run view member; `uses.agents` `scoped`; the guard payload members; "Limits that matter to an engine" (what a scope does not cover: the capability's own pod, a turn on the capability task, a Host entry without a credential, UDP and ICMP, host names at layer 3).
- `docs/capability-server-guide.md`: the `on_tool_call` payload table (`task_id`, `target_scope`).
- `docs/INSTALL.md`: both variables in the variable tables; a "Task target scopes" section (what is enforced where, the order of an upgrade, the catalog `requests` reference with the matcher semantics and hygiene rules, the no-credential Host entry limit); a "Per-task network policies" section (the gate, deny ranges, the RBAC component, the CNI requirement and canary, the admission-policy reference, the accepted risk); "Upgrading to task target scopes (migration 0125)"; the metrics; the egress-profile section's NetworkPolicy sentences.
- `docs/ADMIN-API.md`: the egress `reason` list, the capability manifest `uses.agents` `scoped`.
- `docs/channel-adapter-guide.md` and `crates/proto/proto/kubeclaw/channel/v1/channel.proto` (comment): the two new reasons in the denied-summary reason lists.
- `docs/PROJECT-STATE.md`: the risks of section 12, numbered from the next free number (`grep -n '^5[0-9][0-9]\. ' docs/PROJECT-STATE.md`; re-check before writing), the status row and "Current numbers" (migration 0125, two variables). Move the highest-risk pins together: `e2e/tests/docs_governance.rs`, `e2e/tests/docs_runtime_safety.rs` and the "unexpected risk" pin in `e2e/tests/install_render.rs`.
- `CHANGELOG.md` `[Unreleased]`: Added (`target_scope`, `scoped`, catalog `requests`, the reasons, the policies and variables, the metrics); Changed (`DelegationClaims` and the broker mints take a scope claim; a scoped call that needs a profile pod is refused unless policies are on); Operator change (migration 0125, upgrade order, full stop in active mode).
- Stale text: the `egress.rs` module comment, the `deploy/base/networkpolicy.yaml` header, `e2e/manifests/egress-profiles.yaml` ("KubeClaw never writes this"), the `Reason` doc comments, `public_audit_text`'s no-path statement stays true (the new lines are separate).
- `docs/DOC-TESTS.md` and a new `e2e/tests/docs_task_target_scope.rs` pin the new statements; `docs_env_reference`, `docs_derived`, `docs_admin_api` and `docs_openapi` are run and `docs/openapi.json` regenerated.

## 11. Test plan

### 11.1 Unit (no database)

Part 1
- `crates/broker/src/scope.rs`: `scope_validation_table` (every text of 6.1, each with a valid sibling); `canonical_form_is_order_independent_and_idempotent`; `ports_are_sorted_merged_and_deduplicated`; `host_canonicalisation_table` (case, trailing dot, punycode, `0x7f.1`, decimal IPv4, IPv4-mapped IPv6, bracketed IPv6, empty, with port); `wildcard_suffix_never_matches_the_apex_and_matches_deep_labels`; `cidr_floor_and_host_bits`; `limits_hold_at_the_boundary_and_fail_one_past` (16 targets, 32 rules, 96-byte path, 4 methods, 8 ports, 2048 bytes); `claim_round_trips_and_carries_the_root`.
- `crates/broker/src/decision/requests.rs`: `star_matches_one_nonempty_segment`; `double_star_matches_zero_or_more_and_a_trailing_slash`; `trailing_slash_and_case_are_significant`; `deny_wins_over_allow`; `deny_only_allows_everything_else`; `allow_list_refuses_the_unmatched`; `methods_are_exact_and_head_is_not_get`; `two_double_stars_are_bounded_in_work`; `rule_grammar_table`; `hygiene_table` (each of `%2f %5c %2e %00 %25` in both cases, backslash, `//`, depth 65, each with a clean sibling).
- `crates/broker/src/token.rs`: `scoped_mint_uses_the_scoped_typ_and_unscoped_does_not`; `verify_requires_tsc_exactly_for_the_scoped_typ`; `an_old_verifier_refuses_the_scoped_typ` (a frozen copy of the previous `verify`); `verify_tunnel_refuses_a_tsc`; `delegation_scoped_needs_turn_or_task_mode`; `scoped_token_over_16_kib_is_refused_at_mint`; `mint_tunnel_cannot_carry_a_scope`.
- `crates/broker/src/decision/*`: `name_target_admits_and_the_rest_is_out_of_scope`; `default_ports_are_80_and_443`; `cidr_filters_the_pinned_dial_list`; `an_empty_filtered_list_is_out_of_scope_and_a_path_denial_is_path_not_allowed`; `the_checked_list_is_the_dialled_list` (a second answer is never dialled); `two_targets_are_a_union`; `catalog_and_scope_rules_both_apply`; `a_target_with_requests_needs_connect_for_connect`; `range_literal_is_checked_against_cidr_targets`; `dynamic_host_outside_the_scope`; `public_path_host_and_connect_authority_are_canonicalised`; `unscoped_token_decisions_are_unchanged` (the existing suites untouched); `a_host_entry_without_a_credential_is_not_scope_enforced` (pins TS20); `method_override_headers_are_removed_when_rules_apply`; `a_refusal_reads_no_secret_and_resolves_nothing` (counting secret store and resolver); `refusal_audit_lines_never_carry_a_path`; `scope_root_appears_on_every_scoped_line`.
- coordinator: `target_scope_body_table` (`validate_run_body`: foreground refused, model `run_agent` still refuses it, valid scope parsed); `scope_claim_for_call_table` (non-run context no read, run without scope task, unscoped row, scoped row, missing row, database error); `mint_inventory_is_pinned`; `scope_from_none_only_for_the_api_key_start` (source scan); `egress_for_scope_refuses_a_profile_pod_when_policies_are_off`; `conversation_warm_profile_sandbox_is_refused_in_a_scoped_run`; `reason_phrase_table_names_both_new_reasons`; `tool_call_args_carry_scope_only_when_scoped`; `view_json_has_target_scope`; `uses_agents_scoped_round_trips_and_old_decoder_refuses`.

Part 2
- `jobs/k8s/scope_policy.rs`: `cidr_target_becomes_an_ipblock_with_tcp_ports`; `port_ranges_use_end_port`; `strictly_contained_deny_ranges_become_excepts`; `a_target_inside_a_deny_range_is_refused`; `excepts_never_cross_families`; `a_scope_with_no_cidr_target_builds_no_policy`; `dns_policy_shape`; `names_labels_and_annotation`; `hash_changes_with_the_scope_and_the_deny_ranges`; `built_policy_is_a_pure_function_of_scope_and_config`.
- `config.rs`: both parsers (default, bounds, non-digit CIDRs, empty, host bits), the gate on without deny ranges is a startup error, the two names in the env list.
- `jobs/k8s/spec.rs`: `scoped_profile_pod_has_the_task_scope_label_and_not_the_profile_label`; `cluster_dns_profile_adds_the_dns_label`; `unscoped_profile_pod_is_byte_identical` (existing goldens); `warm_pod_carries_the_task_scope_label`.

### 11.2 Integration (real Postgres, fake runner, wiremock upstreams)

Store (`crates/store/tests/task_target_scope.rs`): `migration_0125_columns_check_and_trigger` (CHECK refuses one column set; trigger refuses an UPDATE of a non-null scope, a first set whose root is not the row, and an identical re-set; allows the first set on the row, and unrelated updates); `create_task_copies_scope_and_root_from_the_named_row`; `scope_from_none_copies_nothing`; `first_scope_set_happens_under_the_parent_lock`; `equal_scope_on_a_later_start_is_inherited_and_a_different_one_conflicts`; `scope_after_an_unscoped_run_is_too_late_even_when_that_run_ended`; `scoped_entry_without_a_scope_is_refused_and_writes_nothing`; `a_refused_start_spends_no_nested_call_budget`; `concurrent_first_starts_one_scoped_one_unscoped_end_consistently` (both orders); `a_capability_task_started_under_a_scoped_run_keeps_the_root`.

Coordinator (`crates/coordinator/tests/task_target_scope.rs`, fake runner, wiremock capability):
- `capability_started_run_with_a_scope_stores_it_and_echoes_it` (202 and replay views, audit row); `second_run_without_a_scope_inherits`; the three refusals with their statuses and texts; `scope_in_a_foreground_body_is_a_400`; `an_api_key_run_cannot_set_a_scope`.
- `foreground_job_token_is_scoped` and `background_job_token_is_scoped` (the fake runner records the staged token; `verify` shows `broker-scoped` and the root); `user_credentials_token_is_scoped`; `turn_delegation_is_scoped_and_the_child_inherits`; `unscoped_runs_and_turns_mint_the_old_types`; `scope_lookup_failure_refuses_the_call_before_the_guards`; `a_mint_over_the_ceiling_refuses_the_call_never_downgrades`; `guard_payload_names_the_scope_in_a_scoped_run_and_not_otherwise`.
- Existing binaries that encode old behaviour and are run too: `capability_background_runs`, `agent_run_api_start`, `gateway_pipeline`, `egress_events`, the sandbox and warm sandbox binaries, `docs_openapi`.

Broker (`crates/broker/tests/task_scope.rs`, the real listener and the in-process Envoy adapter testkit): in-scope request allowed, out-of-scope refused with `out_of_scope` in the audit line and the reported event, path rules on a catalog entry, CONNECT with and without `connect: true`, a rebinding resolver (second answer outside the scope never dialled), a no-credential Host entry reachable (the limit).

Conformance (`conformance/egress/src/cases/scope.rs` and additions to `cases/path.rs`, run against the Rust plane and the Envoy plane with no divergence entry): `scope_name_allowed_and_other_host_refused`; `scope_port_refused`; `scope_cidr_literal_range_entry`; `scope_cidr_resolved_list_filtered`; `scope_path_rules_allow_and_deny`; `scope_connect_needs_the_flag`; `scope_websocket_handshake_is_path_matched`; `scope_dynamic_service_outside_refused`; `catalog_rules_allow_deny_and_default`; `catalog_rules_deny_wins`; `encoded_slash_refused`; `encoded_dot_refused`; `backslash_and_double_slash_refused`; `percent_25_refused`; `trailing_slash_is_a_different_path`; `method_mismatch_refused`; `method_override_header_removed`; `refusal_is_403_with_the_fixed_body`; `query_is_never_in_the_audit_line`; `scoped_token_refused_by_the_tunnel_route`; `unscoped_token_unchanged`.

Part 2 (fake runner records policy operations): `policy_is_created_before_the_first_profile_pod`; `a_create_failure_fails_the_start_and_starts_no_pod`; `a_409_with_the_same_hash_is_done_and_a_different_hash_is_replaced`; `a_now_invalid_target_fails_the_start_with_the_fixed_text`; `the_sweep_deletes_policies_of_an_ended_engagement`; `the_sweep_keeps_policies_while_a_task_with_the_root_runs` (a copied capability task outliving its root); `the_sweep_replaces_a_stale_hash`; `the_sweep_is_leader_only`; `gate_off_refuses_a_profile_pod_and_gate_on_without_the_component_is_refused_with_the_fixed_text`.

### 11.3 Cluster e2e (`e2e/tests/task_target_scope.rs`, one file)

- `scoped_run_in_scope_ok_and_out_of_scope_refused`: the echo capability gains a tool that starts a scoped background run (`target_scope` naming the e2e upstream fixture) whose script calls the HTTP tool at the fixture (200) and at a second fixture host (403, `out_of_scope` in the egress events, in the approval UI and in the run's denied summary); a second run of the same task inherits.
- `catalog_path_rules_refuse_with_path_not_allowed`: one e2e catalog entry with `requests`, a 403 for a denied method and for an encoded slash, `path_not_allowed` in the audit line and the egress event, rendered verbatim by the approval UI.
- Part 2: `raw_connect_from_a_scoped_profile_pod_stays_in_scope`: with the e2e profile that enforces policies, a profile-bound tool in a scoped task reaches the fixture inside the scope `cidr` and cannot connect to one outside it, and the broker-only baseline still works; `policy_removed_after_the_task_ends` (the policy exists while running, is gone within the sweep interval after the task is cancelled).
- Gate map: `crates/store/migrations/0125* @full`; the token `task_target_scope` appended to the lines of `crates/broker/src/decision/*`, `crates/broker/src/token.rs`, `crates/broker/src/catalog.rs`, `conformance/*` (the egress suite), `crates/coordinator/src/turn/*`, `crates/coordinator/src/gateway/*`, `crates/coordinator/src/jobs/k8s/*`, `crates/coordinator/src/task/*`, `crates/store/src/task.rs`, `crates/proto/schemas/*`, `deploy/components/task-network-policies/*` and `e2e/manifests/capability-echo.yaml` (an existing entry's tokens stay).
- The cluster run has not been done at the time of writing; the integration level and the shared conformance suite on both planes are the evidence until it is. The policy cases need a CNI that enforces `ipBlock` and `endPort`; on a cluster without one they are skipped, as the egress-profile cases are.

## 12. Rollout, residual risks and implementation order

Rollout
- Order: (1) upgrade the broker everywhere (it accepts both token types and the catalog member; nothing mints a scoped token yet); (2) only then write catalog `requests` (an old broker refuses a catalog that has them); (3) full stop of the coordinators (scale to 0, apply migration 0125 with the new image, scale up; a release that carries a migration is a full stop in active mode, `release_gate.rs`); (4) register capabilities with `scoped: true` and start scoped runs; (5) optionally install the `task-network-policies` component, set both variables and enable the gate.
- An old coordinator still running refuses a manifest with `scoped` (and cannot decode one), ignores the new columns and mints unscoped tokens: never run one beside a new one, and never roll the coordinators back while scoped tasks run (end them first; a rolled-back coordinator reads their rows as unscoped). The broker may be rolled back before step 3 without effect and after it only with every scoped task ended (an old broker refuses scoped tokens, which fails the calls closed).
- Defaults change nothing: no scope, no rule, no gate means identical tokens, decisions, pods and policies.
- Implementation order. Part 1: migration and store (`scope_from`, `ParentLink.scope`, the trigger), then `scope.rs`, the matcher and `requests.rs` with the token types, then the decision steps and conformance cases, then the coordinator (start API, `ScopeClaim` plumbing, view, guard, reasons), then docs and e2e. Part 2: the builder, the runner methods and the sweep, the label replacement, the config and component, then docs and e2e. Each part is reviewed and gated on its own.

Residual risks (numbered after the highest existing risk, see section 10)
- A scope covers the calls of a task's runs, not everything the engagement's software does: a capability pod's own egress, a model turn on the capability task and the coordinator's own provider calls are not task-attributable and not scoped. An engine that needs its own pod's traffic confined must do it with its own network policy.
- A Host entry without `credential_ref` never verifies a token, so a scoped task can reach it like any workload. Give such entries a credential, or accept them as open to every workload.
- A name target admits whatever its name resolves to (past the broker's deny-list): whoever controls the DNS of an in-scope name controls where it points. A CIDR target is the tighter statement.
- Path rules match the serialised path only: no query, header or body; a query-borne method override, a `;` matrix parameter and double-decoding upstreams other than `%25` are not covered (a rule that matters should deny by method and prefix). Dynamic-service rows have no catalog rules.
- The audit of allowed requests stays in the broker's stderr (now with `scope_root`); only refusals reach the store. A refusal carries no path (a path can hold a secret), so debugging a rule is by `rule=` and the operator's own catalog.
- Per-task policies: the coordinator account can create and delete every NetworkPolicy of its namespace (RBAC cannot restrict `create` by name; the restriction is in code and optionally in an admission policy); the cluster's CNI must enforce `ipBlock` egress with `except` and `endPort`, and a CNI that ignores `except` leaves a profile pod unconfined to the scope (one without `ipBlock` support fails closed; the broker still enforces its side); TCP only; no host names at layer 3; `ping` profiles get no ICMP; a missing or slow policy leaves a pod broker-only, never wider; a policy can outlive its engagement by one sweep interval.
- A scope binds runs started after it is set and the tasks they create; tasks the capability's own turns created earlier stay unscoped and are not scoped retroactively.
- A scope is set once and shared by all runs of the capability task: a mistake is fixed by ending the task and starting a new one; a scope cannot be added after an unscoped run (`target_scope_too_late`), so a capability that wants scoped runs must send the scope on its first one (or its entry must be `scoped: true`).
- A scoped token's oversize or lookup failure refuses the call (never an unscoped call); a deployment with many large service descriptors per user may see `mint_oversize` refusals in scoped runs.
- A scoped run's conversation-scoped warm sandbox of network `profile` is unusable in both gate states (TS28); task-scoped warm sandboxes are the supported form. With the gate off a scoped run also cannot use registry tools with a profile, per-call profile sandboxes or task-scoped warm profile sandboxes; with the gate on it can (TS28, TS34).

## As built (Part 1)

Where the shipped Part 1 differs from, or settles, the text above:

- The stored-scope CHECK allows 4096 bytes of jsonb text, not 2048; the exact 2048-byte limit is enforced by the parser, and a compact scope at the limit still fits the check.
- The hygiene reference in TS14 is TS23.
- A CONNECT refusal keeps the empty body every CONNECT refusal has (TS24 gives the HTTP bodies only).
- `ScopeStart::Set` takes the canonical JSON value, not a `&TargetScope`.
- The scope view is built by `ScopeView::of(&Claims)` at every verifier, not returned by `verify_capability`.
- The scope lookup runs at admission, before the guards, and its result travels with the admitted call.
- The canonical form always spells the default ports out (a `host` target with no `ports` is stored with `[80, 443]`).
- A target's `requests` apply to a dynamic `/s/` call on the path as forwarded, including `path_prefix`.
- A Public entry with catalog `requests` is path-mode only and is never offered to a CONNECT (section 6.6).
- Hygiene also refuses a percent-encoded unreserved character (TS23, kind `encoded_unreserved`), in upper or lower hex.

## As built (Part 2)

Where the shipped Part 2 differs from, or settles, the text above:

- The start-time deny check runs in the gateway run handler, right after the body validates, not in the launcher. It uses the same comparison as the call-time check, so a start never accepts a scope that a call would refuse.
- Its 400 text names the offending `cidr` target, not a position: the comparison walks the canonical (sorted) order, which is not the order of the request.
- `WarmPodSpec` carries the call's `ScopeClaim`, not a bare scope root.
- A warm row is bound to the claim through the warm fingerprint, but only for pods of network `profile`: a `broker` or `none` warm pod holds no broker token and its egress ignores the claim, so it keeps the bare fingerprint and is reused across scoped and unscoped calls. An unscoped call always keeps the bare fingerprint.
- The sweep reads the policy list from the API first and the running roots from the store second, so a policy it examines always belongs to a row the store read can see.
- The sweep reads a root's scope from any running row that carries it (the root's own row or a copy), so a root whose own row ended while a copy still runs is judged against the current deny ranges all the same.
- When the sweep finds a target of a still-running root inside a deny range, it stops that root's warm rows before it deletes the policy, and keeps the policy (retrying at the next sweep) if the stop fails, so a warm pod never outlives its policy by being reused.
- Ensure treats a 409 on its uid-preconditioned delete as "changed under us" and converges on the next read, not as a failure.
- Ensure refuses a `kc-task-*` object that is not ours (wrong labels or root), whatever its hash annotation says.
- The RBAC verbs are exactly `get`, `list`, `create` and `delete` on `networkpolicies`; a changed policy is deleted and created, never updated.
- The reference admission policy constrains more than names: the pod selector of a `kc-task-*` policy must hold only the task-scope label (plus the dns label for the dns policy), and the peers must be `ipBlock` only (egress) or the cluster DNS selector pair (dns). The CIDRs and ports inside an `ipBlock` are not checked there; the coordinator's deny list is the only control on them.
- The ensure cache is keyed `(root, hash, dns flag)`, not `(root, hash)` as TS37 says, so a later `dns: cluster` pod of the same root still creates its DNS policy.
- A scoped warm pod that a later call reuses never runs the deny check or the ensure again; the sweep covers it: a deny hit stops the root's warm rows before the policy is deleted.
- The sweep first runs at the first leader tick after a start (a follower that is promoted sweeps at once), not at process start.
- A replacement whose create fails or is cut short (the pass budget) is owed: the sweep keeps an in-memory set of the roots whose replacement did not finish, and every pass first retries the create for those that still have a running task (within the 100 change cap), dropping the entry on success or when the root no longer runs. A failed create is counted as an error, not as a replacement. The set lives in the leader process: after a leader change it is lost, and the policy is created again by the next profile pod start of the root (the call-time ensure); pods already running keep the broker alone until then.
- A conversation-shared profile sandbox is refused again inside the warm dispatch itself, whatever the gate says, with the admission text and metric; admission refuses first, so the dispatch check is unreachable today and only guards a path that skips admission.
- The built-in deny ranges also hold `0.0.0.0/8` and `fd00:ec2::254/128`; `100.64.0.0/10` and `64:ff9b::/96` are left to the operator's list.
- The test names in section 11 for Part 2 are the plan's names, not always the built ones (for example `policy_is_created_before_the_first_profile_pod`, `a_create_failure_fails_the_start_and_starts_no_pod` and `warm_pod_carries_the_task_scope_label` do not exist under those names). The ensure, 409 and deny-order cases are unit tests of the runner and the builder, because the fake runner models no ensure and no deny check; the turn level tests prove the model-visible texts for warm starts and sandbox rows.
- The cluster e2e negative proves the label replacement (a scoped pod loses the profile allowance, TS34), not the narrowness of the `ipBlock`; the builder's golden tests cover that.
- The cluster e2e (`e2e/tests/task_target_scope.rs`) has run and passed on Cilium with the Envoy egress data plane, covering the raw connect, the policy removed after the task ends, the CIDR allow-list and its narrowing. Other CNIs are untested. It turns the gate on in its own temporary overlay, with the deny list read from the broker's internal ranges, and skips without the host fixtures or a Cilium CNI; the shared e2e manifests keep the gate off and carry only the RBAC component.
