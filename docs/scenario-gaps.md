# Scenario gap analysis

**Date:** 2026-10-30. **Tree:** `v2`. **Scenarios:** `docs/scenarios.md` #1-#10.
**Status update 2026-11-30:** see "Status after phase 1 and phase 2" below; the analysis itself is unchanged history.

One read-only Sonnet subagent traced each scenario through the code and docs. Nothing was built or run, so
"supported" below means implemented and documented, not runtime-verified. The email analysis (#6) was done from specs
and guides only, without reading the Rust paths. The high-severity claims marked ✔ were spot-checked against the
source by the coordinator.

Findings are classified per `foundations-not-features`: an **interface gap** is something KubeClaw core must provide; a
**documentation gap** is an existing interface that is undocumented or hard to find; an **external system** is content
an outside party builds on KubeClaw's interfaces (reference adapters are vehicles, not products).

## Summary

| # | Scenario | Verdict | Top interface gap |
|---|---|---|---|
| 1 | Web chat, username/password | Supported via an OIDC IdP | Local accounts cannot sign in to a channel (medium; may be docs-only) |
| 2 | Remember across sessions | Supported via a capability | Capabilities cannot see DM vs group (medium) |
| 3 | Web search with subagents | Supported (`kubeclaw/run_agent`, `kubeclaw/start_agent`) | Tool calls in a turn run concurrently for opted-in tools ✔ (`parallel_safe`, `parallel_tools`, `KUBECLAW_TURN_TOOL_CONCURRENCY`, results in call order); coordinator-run subagents with operator profiles reuse registry tools under the same gates, in the foreground (parallel) or the background (joinable with `kubeclaw/join_tasks`); a keyed search API still needs an egress entry (low) |
| 4 | PDF summary | Supported ≤ native budget | Hook-derived text retained across turns ✔ (`hook_config.retain`, `_meta["kubeclaw/retain"]`, `read_attachment`); no cap on the text a hook injects into the current turn (low) |
| 5 | Safety review hook | Supported (`on_turn_reply`) | Guard coverage is grant-scoped by default and mandatory with `hook_config.<guard>.scope: "all"` (delivered: mandatory hook coverage); service-mode `/mcp` calls are guarded as `svc:<capability>` (tool-execution hardening C8; `ask` is refused and a guard chain stops at hop 2) |
| 6 | Send an email | Supported via HTTP mail APIs | No credential injection for SMTP AUTH ✔ (high if SMTP is in scope) |
| 7 | Signal | Core side done; adapter unbuilt | Retraction delivered (`MessageRetracted`, best effort); no edit event; no disappearing-message timer (low) |
| 8 | nmap scan | Partial | No argument-aware authorization ✔ (high) |
| 9 | Failure notification | Model-only | No typed tool-failure event on the channel protocol ✔ (high) |
| 10 | Register an MCP server | Supported for in-cluster HTTP | No OAuth for remote MCP; no stdio (tool-surface control: done, capability `tools`) (medium) |

## Status after phases 1 to 3 (2026-12-02)

The analysis above is dated 2026-10-30 and is kept as written. This section records where each scenario stands now, on the integration branch
`programme/arch-review` (phases 1 to 3 were merged there and have since been merged to `main`). Statuses are
**present** (implemented and documented), **partial** (a documented limit or missing piece) or **absent** (not built). Like the
analysis, they are from code and docs, not a fresh run, except where the evidence names a gate test. Scenarios 1, 2 and 7 rest on
out-of-tree components (`kc-http-channel`, `kubeclaw-capability-rag`, `kubeclaw-channel-signal`): their status comes from the README
ecosystem table and, for Signal, a read of the adapter's own README and source; none was re-verified against this checkout, and their pins are
behind core.

Phase 1 changed these things that touch the scenarios: runtime visibility (metrics, `/readyz`, pool sizing, loop liveness; since remediation R1 `/healthz` fails with a 503 once a registered loop ended unexpectedly, so the kubelet restarts the pod), central
admin authorization, retention of operational rows, a Postgres backup and restore component, durable turn rows with restart
recovery, and the store and module refactors (no behaviour change). Phase 2 changed documentation only: root README with the
ecosystem table, INSTALL (quick start, sizing, HA, uninstall, keyring rotation, backup), ADMIN-API field lists and 409 table, author
guide manifest references, and derived doc tests with no undocumented CLI path or manifest field.

### The ten scenarios

| # | Scenario | Status | Evidence and what changed since 2026-10-30 |
|---|---|---|---|
| 1 | Web chat, username/password | partial | The scenario needs a user to log in with a username and password and chat. Core has no local-session verification scheme and local accounts still sign in only to the admin API, so the password login exists only outside core: an OIDC IdP with password login behind the web adapter, or the out-of-tree `kc-http-channel` adapter's local users mode (README ecosystem table; adapter pin behind core, not re-verified here). The end-to-end recipe is INSTALL "Quick start". |
| 2 | Remember across sessions | present (out-of-tree capability; not re-verified against this checkout) | The memory capability (remember/forget tools, recall) is external: `kubeclaw-capability-rag` (README table). Core provides the hooks it uses: `on_turn_pre`, `on_principal_erased` and the opt-in `conversation_kind` claim. A user-initiated "forget me" now exists in core (`/forget-me`, opt-in `KUBECLAW_SELF_ERASE`; it fans out `on_principal_erased`). |
| 3 | Web search with subagents | present for the subagent mechanism; web search itself is operator-supplied | The search tool is not in core: the operator supplies an egress catalog entry (public or keyed) or a search capability, and a profile that allows it. `kubeclaw/run_agent`, `kubeclaw/start_agent`, `kubeclaw/join_tasks`, operator profiles, capability-started runs through `POST /v1/agent-runs` (PROJECT-STATE subagent rows, merged to `main`). New on the integration branch: a restart no longer loses a running foreground turn: it is continued from its stored transcript under its own turn id (turn resume; a turn that cannot be resumed ends with `coordinator_restarted`), and background runs resume by lease (durable turns; INSTALL "High availability and restarts"). One coordinator replica unless the opt-in active mode runs several (INSTALL "Running several coordinators (active mode)"; risks 111, 169). |
| 4 | PDF summary | present | Unchanged: native up to 5 MiB within the budget, a by-handle `on_attachment` capability above; retained derived text (`hook_config.retain`). The model still cannot route an earlier large attachment to a by-handle capability. |
| 5 | Safety review hook | present | `on_turn_reply` with `scope: "all"` mandatory coverage and `include_rich`; unchanged. Service-mode `/mcp` calls are guarded too (C8). |
| 6 | Send an email | partial | Through HTTP mail APIs with broker-stamped keys and approvals. Still absent: SMTP AUTH credential injection, OAuth for per-user mailboxes, an enforced recipient restriction beyond what a `kubeclaw.on_tool_call` guard can do. |
| 7 | Connecting via Signal | present (out-of-tree adapter; not re-verified against this checkout) | Supersedes the 2026-10-30 verdict "adapter unbuilt". The adapter exists out of tree (`kubeclaw-channel-signal`, pinned to an older core revision): its README and source (`src/link.rs`, `src/envelope.rs`, `src/bridge.rs`) show `adapter_attested` with `credential_mode: local`, direct messages, opt-in groups, attachments, typing, acks, tool-failure rendering, retractions (a Signal delete for everyone becomes `MessageRetracted`, tested in `bridge.rs`) and rosters; its own tests use a fake signal-cli, and no run against a live Signal account is recorded here. Still no inbound edit or disappearing-timer event. |
| 8 | nmap scan | partial | Tool arguments now reach a `kubeclaw.on_tool_call` guard (cross-cutting #1, delivered), so a guard can refuse out-of-scope targets; the operator still writes that guard and the NetworkPolicy `ipBlock`, `NET_RAW` needs a privileged or exempt namespace, and there are no partial results. |
| 9 | Failure notification | present | Typed tool failures (`OutboundEnd.tool_failures` behind `Features.tool_events`), hook notices, and on the integration branch metrics, `/readyz` and loop-liveness gauges for operators (INSTALL "Metrics"). Still open: the circuit-breaker outage is visible to operators, not to the user; background failure wording is an LLM turn. |
| 10 | Register an MCP server | partial | In-cluster streamable HTTP, tools only, per-tool grants, health probe, tool-surface control (capability `tools`). Still absent: OAuth for remote MCP servers, a stdio transport, per-user upstream identity for unmodified servers. |

### Capabilities the programme calls scenarios (not in `docs/scenarios.md`; phase 3 works on them)

These are not in `docs/scenarios.md` and have no per-scenario analysis above. The statuses below are today's, from the code and docs.
Phase 3 scenarios are built; the rows below are their current status.

| Scenario | Status | Evidence today |
|---|---|---|
| Single-user self-host first run | partial | One command on minikube now works: `scripts/quickstart/up.sh` builds five images from the checkout, installs the production overlay plus quick start components on its own profile, seeds the admin, registers a channel and the user `me`, and `chat.sh` answers (demo fake model or a real key); INSTALL "Quick start on minikube (one command)"; first cold run about 19 min, cached re-run 174 s. A Helm chart now exists for your own cluster (`charts/kubeclaw`, generated from the production overlay, with an opt-in bootstrap hook; INSTALL "Install with Helm"; remediation R3b-2), and `scripts/release.sh` builds and pushes the three core images. Unmet: the images are not published (the maintainer's `scripts/release.sh 0.1.0 --publish`), the quick start covers minikube only (no other clusters or registries), no browser UI (kc-http-channel local mode), and no released channel adapter (the Helm path ends at an admin account; a first chat needs an adapter you build or deploy yourself, only the minikube quick start builds one). A live model turn through the chart is untested (the chart e2e stops at the admin login and `helm upgrade`; the minimal values only have a render assertion that the broker may dial 443, risk 451), and the released images are x86_64 only. The manual INSTALL path is unchanged. |
| Team token and cost accounting, budgets | present | Every model call is recorded in a ledger (`llm_usage`, migration `0092`) and a daily rollup (`llm_usage_daily`) per principal, channel instance, model and source (turn, subagent run, compaction, gateway), with uncached input, cache-creation, cache-read and output tokens. Prices come from `KUBECLAW_MODEL_PRICES`; cost is exact micro-USD. Budgets (`tokens` or `cost_usd`, per `day` or `month`, UTC) can be set per user, group or channel instance and are enforced before every model call of the turn loop, subagents and gateway (messages, chat and embeddings routes); compaction and the reply summary are recorded but never refused. A refused turn tells the user `usage budget reached (...)`. Admin API `PUT\|GET\|DELETE /admin/usage/budgets`, `GET /admin/usage` and `/admin/usage/calls`, grant `admin:usage`, and `kubeclaw-admin usage report\|calls\|budget` (ADMIN-API "Usage and budgets", INSTALL "Usage accounting and budgets"); retention classes `usage` (90 days) and `usage_daily` (400 days); metrics `kubeclaw_llm_tokens_total`, `kubeclaw_llm_cost_microusd_total`, `kubeclaw_llm_calls_total`, `kubeclaw_llm_usage_unmeasured_total`, `kubeclaw_usage_write_failures_total`, `kubeclaw_budget_refusals_total` and `kubeclaw_budget_check_failures_total`. Residual limits (risks 405-410): turn and subagent spend can overshoot by one model call per in-flight call (gateway LLM calls reserve their worst case, risk 500); a budget-read error fails open and a ledger write failure undercounts; models without a price count 0 against a cost budget (`unpriced_calls` shows them); calls without a usage block and dropped gateway streams are unmeasured; there is no self-service view or tool for a user's own usage; quotas still count calls, not tokens (risk 115); transcription and speech spend is outside the ledger and the budgets (risk 469, INSTALL "Voice and audio"). A tool or capability that declares the coordinator's own model credential (`anthropic` or a configured gateway upstream entry) can still call the provider through the broker with the operator's key, outside the ledger and the budgets; registration only warns (risk 441, remediation R1). A compaction cancelled mid-stream now records what was measured. |
| Long-running autonomy across restarts | present | Schedules, background tasks, background agent runs (resumed by lease) and durable `turn` rows. A turn that was `running` when the coordinator stopped (a user's message, a scheduled firing, a task or task-group follow-up) is continued after the restart from its durable transcript under its original turn id, after a SIGKILL, a node loss or a SIGTERM alike; a scheduled firing that crashed before its prompt was stored is run again; a queued message runs after it (`KUBECLAW_TURN_MAX_RESUMES`, default 3; `KUBECLAW_TURN_RESUME_MAX_AGE_SECS`, default 3600; INSTALL "High availability and restarts"). Remaining limits: one coordinator replica unless the opt-in active mode is enabled (risks 111, 169, 417, 420); tools are never re-run and a call in flight is reported "may or may not have completed", so a resumed model may repeat a side effect (set `KUBECLAW_TURN_MAX_RESUMES=0` for non-idempotent tools; risk 411); narration and tool attachments from before the restart are lost (risk 412); a covered (reply-guard) turn and a turn past its bounds or refused by a re-admission check end `interrupted` (risk 414); no schedule misfire policy (a schedule missed while down fires once, late); every restart that stops a running turn consumes one resume (a crash loop ends it `interrupted`). Remediation R1: the one-replica limit is now enforced by a Postgres singleton lock (a second coordinator waits, not Ready, and exits 70 on any loss of the lock session; residual risks 417, 443); a queued inbound message left by a SIGTERM runs on the next process only when the successor starts within about 120 s and `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS` is above 120 s (else it is resent); a non-`acks` End produced while draining is resent by the next process within the resume limits (a possible duplicate, risks 415, 444). Scenario review S3: an inbound turn cut while its attachment hooks, speech-to-text or `on_turn_pre` run (before its user message is stored) is NOT resumed and the user must send the message again (a window that can last minutes for a voice note or a slow extraction hook); the delegation tokens of a cut attempt are refused after a resume and the per-turn nested-call and subagent-slot counters restart at each resume (risk 478); the startup claim is retried 3 times and a refusal during the drain ends the row `failed` (risk 418). |
| Data governance | present | Retention loop for operational rows (defaults: the outbox and ended `turn` rows are pruned after 30 days; unreferenced blobs are swept after 1 hour; audit, task results and agent runs are kept unless an operator sets `KUBECLAW_RETENTION_*_DAYS`); **conversation retention**: `KUBECLAW_RETENTION_CONVERSATION_DAYS` (default `0`, keep) with a per-instance `conversation_retention_days`, whole idle conversations erased through the audited conversation erase, a per-conversation hold (`conversation hold`) and a preview (`retention conversations`); `DeleteConversation`; operator user erase with `on_principal_erased`; **user self-erasure** (`/forget-me` then `ERASE ME` in a direct conversation, opt-in `KUBECLAW_SELF_ERASE`, refused for administrators and unverified identities); **audit export** (`kubeclaw-admin audit export`, NDJSON, resumable by `--after-id`); Postgres backup and restore, with a **post-restore sweep hold** (`restore.sh` writes a marker and orphan-PVC deletion stays held until `volume orphans release`). INSTALL "Retention", "Audit export", "Backup and restore"; migration `0094`. Limits (risks 33, 421-428): an always-active conversation is never aged (no message-level pruning) and an idle shared or group conversation is deleted for every member; the hold is manual; the audit export can miss a row that committed more than 5 seconds after a newer one; on `none` and `adapter_attested` channels self-erasure trusts the adapter-asserted identity; a self-erase interrupted by a restart is resumed at the next startup, but one that fails (for example the secret backend is down) leaves a disabled, part-erased account until the next start or an operator's `user erase`; restoring an older dump resurrects erased users and deleted conversations, so erasures since the dump must be re-run (no tombstone log); the sweep hold needs an operator release and a restore without `restore.sh` writes no marker. The unreferenced-blob sweep is batched (the hourly pass loops batches of 5000; an upload deletes nothing). Erase scope (remediation R2): an erase scrubs the model's stated tool-call rationale (sets it `NULL`, deletes no row; `rationale_scrubbed` in the counts) on every audit and approval row of an erased user and, for a conversation erase, on that conversation's approval rows and the audit rows reachable by its run ids or approval turn ids; ordinary chat-turn policy audit rows keep theirs until a principal erase or `KUBECLAW_RETENTION_AUDIT_DAYS` (risk 445); the identity rows stay, so an erased user's later message is refused, not served as anonymous. |
| Extension ecosystem (release tags, SDK) | partial | `kubeclaw-capability-sdk` (identity claims and verification, hook types, optional key fetcher and minting ring) and `kubeclaw-channel-sdk` (`ChannelLink`) exist and are used by the ported reference vehicles (two of seven reference channel adapters use the channel SDK, `channel-webhook` and `channel-device`; `channel-http`, `-irc`, `-matrix` and `-web` keep their own link code, and `channel-local` does not dial the coordinator); one versioning policy covers proto, both SDKs and both harnesses (guide section 17); `scripts/release.sh 0.1.0` dry-runs the whole release (packaging of five crates, consumers, both conformance kits, notes) and `CHANGELOG.md` `[0.1.0]` is ready. Remaining: **tag and publish v0.1.0** (the maintainer's release act, `scripts/release.sh 0.1.0 --publish`). The user flips the row to `present` on tagging. |
| External run-agent API | present | A user starts a background run of an agent profile and follows it with `POST /v1/agent-runs` on the admin listener (session token or API key; `kubeclaw-admin run start|list|get|wait|cancel|delete`): asynchronous, idempotent by `Idempotency-Key`, a bounded long-poll (`?wait=` up to 25 seconds), cancel and delete of the caller's own API runs, approvals on request (`--approvals`, decided on `/v1/approvals`). A capability can start a synchronous in-turn run, or, holding a task delegation, background runs under its task, through the gateway (capability author guide 5q; the engine-port recipe is "Porting an agent framework"); the routes share the path and differ in listener, caller and shape. A start is authorized under the system channel `kubeclaw-api`, so it needs the user's grants, a role bound to the channel instance and the instance's `ceiling_role` (INSTALL "The agent runs API"; closed until the operator does both), and a start is refused (`404`) until `KUBECLAW_AGENT_RUN_API=true` (get, list, cancel and delete keep working while it is off). Limits: no attachments on a start, no transcript, no event stream (the caller polls), a result is text of at most 16000 characters (the 2000-character preview after task-result retention), 5 active API runs per user by default plus the shared 20 and global caps, one coordinator replica, nothing limits the API's cost until the operator sets quotas and budgets on `kubeclaw-api` (accepted risks 434-440). The routes share the admin listener (9002), so a client outside the cluster needs a proxy that forwards only `/v1/agent-runs*` and `/v1/approvals*` (a reference nginx manifest, `deploy/reference/agent-run-api-proxy/`, is render-tested; INSTALL "Reaching it" and "Getting a credential for an outside client": the key is minted in cluster, an OIDC token is not accepted on `/v1/*`; risk 446); the start cap is exact (one user's starts are serialized, and a waiting user holds no start slot), and an approvals-flagged API key decides a waiting run's approval. |
| Agent-framework engine port (capability-started background runs) | present | An independent agent engine ported into a capability starts its workers as background agent runs under its task: `POST /v1/agent-runs` with `background: true`, `GET /v1/agent-runs[/:id][?wait=]`, `POST /v1/agent-runs/:id/cancel` over the gateway, a per-task cap, deadline capped at the parent's, cascade cancel when the task ends, a `{profile, tools}` ceiling in `uses.agents`, the SDK feature `gateway` and the checklist "Porting an agent framework" (capability author guide). Limits: the result is readable only while the parent task lives (read before completing), children get no follow-up turn and are hidden from the model, a running child survives manifest changes, reach is the profile's tool set (risks 513-519). Capability-started background runs park on approvals (approvals inside capability-started background runs are an operator opt-in per capability and profile (`approvals: true`): the run parks, the user decides on `/v1/approvals`, in a channel or in kc-approval-ui, denial memory is per parent task and prompts are rate limited per user; risks 520-530). |
| Multiple LLM providers with routing and fallback | present | Routing and fallback present: `KUBECLAW_LLM_PROVIDERS` (kinds `anthropic`, `openai_chat`, so OpenAI, Azure OpenAI, vLLM and other Chat Completions servers through broker catalog entries), `KUBECLAW_MODEL_ROUTES` (exact model id to provider), per-provider image support (`noimages`), routed models accepted as profile models; `KUBECLAW_MODEL_FALLBACKS` (chains of at most 3 per model, eligible failures only (429, 5xx, timeout, transport) and never mid-stream, thinking dropped on a hop), served-model accounting (ledger, price and budgets follow the model that answered) and the `provider` metric label with `kubeclaw_llm_fallbacks_total`. Limits: the gateway keeps one upstream per operation (risk 457); capability is per provider, not per model (453); a target may have a smaller context window (459); mid-stream failures are not covered (460); worst-case latency and cost multiply (461) (INSTALL "Multiple providers, routing and fallback"). |
| Multi-tenancy | present | One install per tenant, several installs per cluster (scenario 8, `docs/specs/2026-12-03-v2-multi-install.md`): each install has its own namespace, Postgres, broker, keyring, secrets, catalog and admin; the five cluster-scoped objects are named per namespace, the two DNS addresses are set in `install-network.yaml`, secret namespaces and the least-privilege deployer are per install, `broker-ingress` and `restricted-dns-ingress` keep installs apart, and the manual two-install e2e (`MULTI_E2E_OK`, 2026-12-03) checked the Helm path only (two charted installs: broker, Postgres and DNS reachability across namespaces and one admin token); the kustomize tenant copy, the per-install secret namespaces and broker RBAC and the per-install deployer are render-tested, not run on a cluster, and the cross-install coordinator ports are not probed. Limits: each install's DNS ClusterRoles read every pod and Service in the cluster, so mutually untrusted tenants should run single-namespace mode (risk 476); no tenancy inside an install (users, roles and grants still isolate principals, not tenants), per-install overhead (five Deployments and a database each), shared nodes, CNI and kube-dns, no tenant-scoped admin, isolation needs a CNI that enforces NetworkPolicy, and the quick start is single-install. |
| OAuth credential kind in the broker | absent | Skipped by the user's decision (2026-12-03, "Skip this scenario"); it stays absent. Cross-cutting #4 stands: catalog credentials are static secrets (file, Kubernetes or Vault backends); no connect or refresh flow. |
| Voice and audio | present (verified against a fake upstream only; a real-provider format check is outstanding) | Inbound voice notes: a capability that covers an audio item wins; otherwise an opt-in built-in speech-to-text fallback (`KUBECLAW_STT_UPSTREAM`, `KUBECLAW_STT_MODEL`) transcribes it through an OpenAI-compatible broker catalog entry, per attachment, at most 4 per turn, with the transcript retained and reused on resume. Speech output: the `kubeclaw/speak` built-in (`KUBECLAW_TTS_*`, granted by `invoke tool:kubeclaw/speak`). Metrics `kubeclaw_audio_requests_total` and `kubeclaw_audio_request_seconds`; e2e `voice` (INSTALL "Voice and audio", scenario 10, `docs/specs/2026-12-03-v2-voice.md`). Limits: no streaming voice, no voice-note flag in the channel protocol (risk 474), mp3-only output (472), audio spend outside budgets (469), OpenAI-compatible upstreams only, inline voice notes only (large audio needs a `by_handle` capability). |

## Cross-cutting interface gaps

These recur across scenarios and are the strongest candidates for core work.

1. **Argument-aware pre-call authorization (high; #8, #6).** Grants stop at `tool:<name>` /
   `capability:<c>/<tool>`, and guard hooks never received tool arguments ✔ (`docs/specs/2026-10-22-v2-guard-hooks.md:182`; superseded by `kubeclaw.on_tool_call`, see below).
   Core cannot enforce "this user may scan only 10.20.0.0/16" or "mail only to @example.com"; today the tool must
   self-police and a human approver is the only platform check. Shape: an `on_tool_call` guard receiving validated
   arguments (allow/deny/rewrite, fail-closed, before approval and spawn), or declarative manifest `arg_constraints`.
   delivered: `kubeclaw.on_tool_call` (docs/specs/2026-10-30-v2-tool-call-guard.md)
2. **Typed, safe failure signalling (high; #9, also #3, #8).** `CoordinatorMsg` has no tool-event frame ✔
   (`channel.proto:288-299`); tool failures reach only the model, raw `stderr_tail` included ✔ (`turn/mod.rs:545-559`);
   an unreachable capability silently vanishes from the tool list ✔ (`turn/tools.rs:673`); one JobRunner error kills
   the whole turn into a generic `turn_error`. Shape: `ToolEvent{turn_id, tool, status, code, safe_message}` behind
   `Features.tool_events`, a closed `FailureCode` vocabulary (with #142 `ToolError{UserFacing, Internal}`), and a
   fixed health note (in the system prompt) when a granted capability is omitted for health.
   delivered: typed tool failures (docs/specs/2026-10-30-v2-typed-tool-failures.md), with one
   documented deviation from the shape above: the carrier is `OutboundEnd.tool_failures` (`ToolFailure{tool, code, message}`) behind
   `Features.tool_events`, not a live `ToolEvent` frame, and no stderr is removed from the model's view (spec 4.9).
3. **Hooks cannot reach the user (medium; #9, #5, #8).** `on_tool_result`, `on_task_complete` and `on_turn_post` can
   observe failures and outcomes but have no "notify" verdict and there is no principal-to-channel routing. Shape: a
   `notice{text}` verdict delivered as an `ORIGIN_UNSOLICITED` End.
   delivered: hook notices (docs/specs/2026-10-30-v2-hook-notices.md), with one documented deviation from the shape above: the carrier is `_meta["kubeclaw/notice"]` on the three observer hooks, not a `notice{text}` verdict, delivered to the conversation the hook ran for (no principal-to-channel routing). A capability with no hook and no turn (a schedule, a webhook, a watch) reaches a user the same way only after that user switched it on with `/notices on <capability>`: `POST /v1/notices` (docs/specs/2026-12-27-v2-capability-notices.md), delivered to the one conversation the user chose, still with no routing to any other channel.
4. **OAuth connect and refresh in the broker (medium-high; #6, #10).** Per-user Gmail/Graph mailboxes and remote OAuth
   MCP servers both need a broker-held refresh token minting access tokens per request. Skipped by the user's decision (2026-12-03); stays absent. Deferred in
   `docs/specs/2026-10-10-v2-secret-backends.md:34,46`. Shape: an OAuth credential kind usable by catalog entries and
   capability `upstream`.
5. **Background work: progress, output spill, join (medium; #3, #8).** Progress notes + final-output spill delivered; the join delivered (cycle 5b, `kubeclaw/join_tasks`); partial-result streaming is not built.
   (A joined group of 2 to 20 tasks yields ONE follow-up turn when every member is finished or the wait has passed, `docs/specs/2026-10-30-v2-task-join.md`; ungrouped tasks still yield one follow-up each.)
   delivered: task progress notes and output spill (docs/specs/2026-10-30-v2-task-progress-and-output.md), with one documented deviation from the shape above: a gateway self route (`POST /v1/tasks/self/progress`) and a chunked upload (`/v1/tasks/self/output`) behind a `background.reporting` manifest flag, not "partial results".
6. **Mandatory hook coverage (medium; #5, also #8 approval).** Guards apply only to principals holding
   `invoke capability:<name>`; a new role without it is silently unreviewed. Shape: registry `scope: "all_principals"`
   for guard hooks, or an admin coverage report.
   delivered: mandatory hook coverage (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md): per-hook `hook_config.<guard>.scope: "all"` on the four guard hooks, `admin:roles` to set or change it, a service delegation (never the user's) for the guard, and `on_tool_call` on user-mode `/mcp` calls. The coverage-report option was not built (a mandatory scope removes the failure mode instead of reporting it); service-mode `/mcp` calls were left unguarded then and are guarded since tool-execution hardening C8 (`on_tool_call` only).
7. **Conversation context for capabilities (medium; #2, #7).** `conversation_kind` is not in identity claims or hook
   args, so a memory capability may recall private facts in group rooms. Signal-style message retraction is likewise
   absent. Shape: an opt-in `conversation_kind` claim; an inbound `MessageRetracted{native_message_id}` that redacts the
   stored transcript entry.
   delivered: conversation context (docs/specs/2026-10-30-v2-conversation-context.md): the opt-in
   `identity_claims.conversation_kind` claim (`"direct"` only for a conversation the adapter always marked DIRECT; `on_task_complete` and service mode read `"group"`) and the
   adapter frame `MessageRetracted` (`ChannelMsg` field 6, `Features.retractions` field 11), which tombstones the stored message in place. Best effort: derived assistant and
   tool rows and capability-held copies are not recalled, and no `on_message_retracted` hook exists.

## Per-scenario findings

### 1. Web chat with username and password login

- **Path today:** an independent web adapter does OIDC Authorization Code + PKCE against an IdP; the ID token rides
  `Inbound.signed_payload` and is verified on every message (`docs/channel-adapter-guide.md` §8a,
  `reference/channel-web`). Users are auto-provisioned with no grants. Chat, streaming, history, cancel, attachments and
  durable ack are all supported.
- **Interface gaps:**
  - (medium) Local accounts authenticate only to the admin API (`crates/coordinator/src/auth/local.rs:56`); no channel
    verification scheme accepts them. Shape: a `local_session` scheme, or a supported "coordinator as OIDC issuer". If
    an external IdP with password login (Dex, Keycloak) is the intended answer, this is a docs gap.
  - (low) `History`/`DeleteConversation` are scoped to the adapter, not the verified principal (risk 280).
  - (low) No per-token revoke for channel identities on logout.
- **Docs:** no end-to-end "password web chat" recipe; nothing states that seeded local-account passwords cannot sign in
  to a channel; §13 `adapter_attested` is written device-first.
- **External systems:** web front end (login, sessions, refresh, logout, conversation list); OIDC IdP with password
  login; operator role bindings and registration mode.

### 2. Remembering something across sessions

- **Path today:** a memory capability exposes `remember`/`forget` tools, learns the caller from the identity token
  (`sub` is the user UUID, so memory follows linked channels), stores in its own DB/PVC (KubeClaw manages no capability
  storage by design), recalls via `on_turn_pre` with `first_turn`, can capture via `on_turn_post`, and erases on
  `kubeclaw/on_principal_erased`.
- **Interface gaps:**
  - (delivered) `conversation_kind` identity claim for capabilities; see cross-cutting #7.
  - (delivered) A user-initiated "forget me": `/forget-me` then `ERASE ME` in a direct conversation (opt-in `KUBECLAW_SELF_ERASE`) runs the same erase as `user erase` and fans out `on_principal_erased`.
  - (low) No per-principal storage quota for capabilities.
- **Docs:** no worked memory-capability recipe (pieces across author guide §5b/5c/5h/5m); no warning that `on_turn_pre`
  runs in group rooms; cross-channel `sub` behaviour and unlink semantics unstated.
- **External systems:** the memory capability itself (store, tools, hooks, retention, erasure handling).

### 3. Web search with subagents

- **Path today:** operator-defined agent profiles (`kubeclaw-admin agent-profile put`) and the built-ins `kubeclaw/run_agent`
  (foreground; several in one reply run concurrently) and `kubeclaw/start_agent` (background task, joinable with
  `kubeclaw/join_tasks`). The loop runs in the coordinator, so a subagent calls registry tools and capability tools through
  every per-call gate (re-authorization, argument validation, `on_tool_call` and `on_tool_result` guards including mandatory
  ones, quotas, Job sandbox, egress) and its calls carry lineage (`authz_audit.agent_run_id`). Search egress via `public` catalog
  entries or a keyed entry with a credential position. Results cite via `resource_link` (up to 20 forwarded) -> `consulted_links`.
  An independent orchestrator capability calling `/v1/messages` and `/mcp` remains possible for logic of your own.
- **Closed gaps:** registry tools reachable from a subagent (the loop is in the coordinator, not a capability, so risk 114 does
  not apply); guard coverage of inner calls; parent/child lineage (risk 112 for runs); a join for background runs
  (cross-cutting #5).
- **Interface gaps (accepted v1 limits, spec 9, PROJECT-STATE risks 291-310):**
  - (low-medium) Nested runs are opt-in and one level deep (a profile naming `kubeclaw/run_agent`, `KUBECLAW_AGENT_MAX_RUN_DEPTH`; risks 300, 305, 333-337); approvals and guard asks inside a model-started run work only when the parent turn had a user present (foreground: the parent's prompt; background: the run parks and the owner decides on `/v1/approvals`; a foreground capability-started run still gets no gated tools, and a background one gets them only when the operator opted the capability in; risks 327-331, 520-530), no stored transcript or compaction (both added by the agent run transcripts work: background runs store their transcript and resume, and every run compacts), background runs started by a capability with a task delegation are supported as children of its running task (capability author guide 5q; risks 513-519; no Turn-mode background runs, no Service-mode run-as, no gateway event stream, an unread result is lost once the parent ends), and a capability can start a synchronous, in-turn run (risks 312-315).
  - (low) Attachments pass into a run by handle and a completed run's files come back to the user (capability author guide 5p, "Attachments and files"); residual risks 308-311.
  - (low) Chains of background runs are bounded by `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` (default 3) only when each link ends in `start_agent`, a tool Job start or a capability task start (risk 305).
  - (low) Quotas count calls not tokens (risk 115; token and cost budgets now exist, risks 405-410); a coordinator restart requeues running background runs, recovered by lease within one lease (risks 292, 317-319), one replica unless the opt-in active mode is enabled (risk 111).
  - (low) The subagent metrics are served by the opt-in metrics listener (INSTALL 'Metrics'; risk 316).
- **Docs:** capability author guide section 5p, INSTALL "Operating subagents", ADMIN-API "Subagents"; no keyed-search-API recipe.
- **External systems:** search capability or tool; a profile that allows it.

### 4. PDF summary

- **Path today:** `application/pdf` is allow-listed (`crates/coordinator/src/blob.rs:73`); ≤ 5 MiB PDFs go natively to
  the model if within budget (`context_window/4 − 2048`, else `DocumentTooLargeForModel`); 5-64 MiB needs a
  `by_handle` `on_attachment` capability that fetches via `GET /v1/attachments/:handle`. Small PDFs need no external
  system.
- **Interface gaps:**
  - ~~(medium) Text returned by an `on_attachment` hook is not kept for later turns.~~ Closed (`docs/specs/2026-11-08-v2-retained-attachment-text.md`):
    `hook_config.retain` plus `_meta["kubeclaw/retain"]` stores capped derived text (24000 characters) against the
    attachment and `read_attachment` returns it, also for a blob above 5 MiB. Still open: no cap on the text a hook
    injects into the current turn.
  - (medium) The model cannot route an earlier large attachment to a by-handle capability (`read_attachment` refuses
    large items). Shape: document handle-as-argument, or let `read_attachment` route to a by-handle capability.
  - (low, unverified) No explicit cap or typed error on hook-returned text size.
  - (low) No upload quota (risk 84) or resumable upload.
- **Docs:** handle-as-tool-argument flow undocumented; recipe pieces across four specs; the two "too large" errors not
  tied together; the 413 text names an "extraction capability" the install docs do not.
- **External systems:** PDF extraction/OCR/summarisation capability; operator size and token configuration.

### 5. Safety review stage on all chat output

- **Path today:** a capability serving `kubeclaw.on_turn_reply` can deny or replace the whole reply before delivery.
  A guard can opt in to `include_rich` to review attachments and links and answer `drop_rich` to deliver the text without them.
  Covered turns stream no chunks; fail-closed by default; covers inbound, scheduled and task-result turns; tool results
  are separately guarded by `on_tool_result`; audited as `guard:<cap>` rows.
- **Interface gaps:**
  - (delivered) Coverage is mandatory with `scope: "all"`; see cross-cutting #6.
  - ~~(medium) Rich output (attachments, links) is not reviewed; `reply` is `""` for rich-only replies. Shape: opt-in
    `include_rich`.~~ Closed (`docs/specs/2026-11-10-v2-reply-guard-rich.md`): `hook_config.include_rich` on `kubeclaw.on_turn_reply` sends
    the turn's attachments and links, and `_meta["kubeclaw/drop_rich"]` drops them.
  - (low) No ordered rewrite pipeline; two replacers yield "withheld".
  - (low) No incremental/chunk-level review; full-reply latency is inherent.
- **Docs:** stale "three reserved hooks" (author guide ~:1584); no admin recipe for "review all output" (wildcard
  binding, fail-closed impact, latency); `hook_config` keys not tied to `on_turn_reply` in ADMIN-API.md.
- **External systems:** the safety-review capability (classifier, LLM judge or rules); admin role bindings; optional
  escalation and coverage monitoring.

### 6. Sending an email

*Analysed from specs and guides only.*

- **Path today:** a mail tool or MCP capability wrapping an HTTP mail API (SendGrid, Gmail API, Graph) with the key
  stamped by the broker; `requires_approval` / `approval_tools` shows the user the full args and is fail-closed;
  per-tool grants; inbound attachments by handle; audited.
- **Interface gaps:**
  - (high if SMTP is in scope, else low) The broker's `tcp` entries carry no credential and do no TLS origination ✔
    (`docs/specs/2026-10-26-v2-tcp-entries.md:30`), so SMTP AUTH puts the password in the tool. Shape: a narrow
    `smtp` entry kind, or an explicit "mail goes via HTTP APIs" stance.
  - (medium-high) No OAuth connect/refresh for per-user mailboxes; see cross-cutting #4.
  - (medium) No enforced recipient restriction; see cross-cutting #1.
  - (low-medium) Approval prompt shows handles, not what they resolve to; scheduled sends of a gated tool auto-deny
    (`no_user`) with no queued approval.
- **Docs:** no "send mail" recipe; tool guide tcp section does not say no credential is injected.
- **External systems:** mail tool/capability; per-user OAuth linking service; operator SMTP relay (if SMTP); recipient
  policy enforcement until #1 lands.

### 7. Connecting via Signal

- **Path today:** verified that the core side is built: `adapter_attested` (G7 option A) with fingerprints and
  `needs_relink` on key change, link codes via `kubeclaw/link_device`, CONNECT tunnel with `credential_mode: local`,
  `dm_only` groups, attachments both ways, presence, durable ack, `/secret` redaction, conformance suite with
  `--scheme adapter_attested`.
- **Interface gaps:**
  - (medium) No inbound edit/delete/reaction/disappearing-timer events; deleted messages stay in transcript and model
    context. See cross-cutting #7.
  - (low) `identity relink-instance` deferred; `group_policy: members` was implemented later; tunnel idle (300 s) and cap (8) not
    configurable; IPv4 only by decision.
- **Docs:** no Signal operator walkthrough; no Signal host list for tunnel entries; retention vs deleted/disappearing
  messages undiscussed; voice notes (`audio/aac`) are discussed in INSTALL "Voice and audio".
- **External systems:** the Signal adapter (libsignal or signal-cli with CONNECT support); its PVC and single-writer
  deployment; account registration; a first verified channel for link codes; optional speech-to-text capability.

### 8. nmap scan of an IP range

- **Path today:** operator registers the tool with `run_as`; an egress profile binds `{name, image}` to `NET_RAW`,
  `requires_approval` and an operator-written NetworkPolicy `ipBlock`; runs as a background Job (≤ 7 days) with
  list/cancel; follow-up turn frames output as untrusted.
- **Interface gaps:**
  - (high) No argument-aware authorization; see cross-cutting #1.
  - (high) Target argument not tied to the network control: out-of-CIDR targets are silently dropped by the network,
    not refused. Shape: #1's hook plus one profile per authorised range, or per-grant CIDR parameters.
  - (medium) No audit of target/arguments at Job spawn; profile-bound traffic bypasses broker audit.
  - (medium) Job progress notes and the output spill exist (cross-cutting #5, `background.reporting`); no partial results.
  - (medium) `NET_RAW` needs a PSA `privileged` (or exempt) namespace; only `NET_RAW` allowed.
  - (low) Profile bindings reload on change (last valid version kept); runtime `NET_RAW`/ping untested in e2e.
- **Docs:** no "authorised scan" recipe; whether tool arguments are audited is unstated; PSA implication missing from the
  tool author walkthrough.
- **External systems:** nmap image and wrapper with target validation; scope/engagement record; operator NetworkPolicy
  and CNI flow logs; findings store; range chunking.

### 9. Notification of a failed tool or capability call

- **Path today:** every tool/capability failure becomes an `isError` tool result for the model; the user learns of it
  only from model text, or a generic `turn_error` if the turn dies. Turn-level quota refusals and fail-closed hook
  failures are shown verbatim. Background failures are worded by a follow-up LLM turn.
- **Interface gaps:**
  - (high) No typed failure event; see cross-cutting #2.
  - (high) Failure detail is unfiltered: `stderr_tail` ✔ and capability errors that may name the endpoint
    (`capability/mod.rs:70`); #142 still open.
  - (medium) Circuit-breaker outage is invisible ✔.
  - (medium) One JobRunner error discards the whole batch into a generic `turn_error` (`turn/mod.rs:2480-2500`). Shape:
    convert to a coded per-call `isError` result and continue.
  - (medium) No stable codes for user-actionable cases (#279); hooks cannot notify (cross-cutting #3).
  - (low-medium) Background failure wording delegated to the LLM and costs `llm_turn` quota.
- **Docs:** adapter guide §10 does not say tool failures are model-only; no failure-mode → model-sees → user-sees
  table; hook guides do not mention failure-observer use or its limits.
- **External systems:** failure-notifier capability on the observer hooks; adapters rendering a tool-event frame (after
  #2); operator alerting from `GET /admin/registry/capabilities` health and metrics.

### 10. Registering a new MCP server

- **Path today:** `PUT /admin/registry/capabilities/:name` (grant `admin:capabilities`); streamable HTTP client
  (`capability/mcp.rs`), tools only, listed each turn (≤ 20 pages / 1000 tools), exposed as `<cap>__<tool>` and via
  aggregated `/mcp`; per-tool grants and `approval_tools`; health probe and circuit breaker; unmodified servers fronted
  by the auth sidecar (`reference/capability-auth-proxy`, no published image).
- **Interface gaps:**
  - (medium-high) No OAuth for remote MCP servers; see cross-cutting #4. Shape: manifest `upstream: {url, credential}`
    with the broker supplying `Authorization`, no pod or sidecar.
  - (medium) Per-user upstream identity for unmodified servers (#118).
  - (medium) No stdio transport. Shape: document a stdio→HTTP bridge sidecar convention.
  - (medium) No tool-surface change control: a server that adds or changes tools is consumed live. Shape: admin-pinned
    `tools_allow` or listing digest with a drift event.
  - (low) No dry-run/probe on registration; no MCP resources/prompts; per-tool grants drop hooks and the `/mcp` route.
- **Docs:** no "register an existing MCP server" quickstart; whether `endpoint` may be an internet URL is unaddressed,
  and doing so would send the KubeClaw identity token to an external server; unsupported transports unstated; deletion
  ordering and stale per-tool grants unstated; tool/page caps only in code.
- **External systems:** the MCP server and its auth sidecar; stdio bridge if needed; OAuth broker until the gap closes;
  per-namespace NetworkPolicy; admin/CI registration tooling.

## Documentation gaps common to all scenarios

Every scenario lacked a single worked recipe; the needed facts are spread across `docs/capability-author-guide.md`,
`docs/channel-adapter-guide.md`, `docs/tool-author-guide.md`, `docs/INSTALL.md`, `docs/ADMIN-API.md` and several specs.
A "scenario recipes" section linking each scenario in `docs/scenarios.md` to its manifest fields, grants, hooks and
operator configuration would close most of them.

## Notable risks surfaced

- Pointing a capability `endpoint` at an internet MCP server sends the KubeClaw identity token to that host (#10).
- Raw tool `stderr_tail` and capability error text reach the model and may surface internals (#9).
- A user or role created without a guard's grant silently bypasses safety review (#5).
