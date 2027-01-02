use std::net::SocketAddr;
use std::path::PathBuf;

/// Coordinator configuration, read once at startup from the environment --
/// no config file, matching the pattern `reference/channel-http`'s own
/// `Config::from_env` already uses.
///
/// Task 10 review note: Task 1 declared only `grpc_bind`/`database_url`
/// here (what Task 1 itself needed) even though
/// `e2e/manifests/coordinator.yaml` already staked out five more env vars
/// for the turn loop, blob server and Job runner this task finishes
/// wiring. This struct now reads the full surface that manifest sets.
#[derive(Clone)]
pub struct CoordinatorConfig {
    pub grpc_bind: SocketAddr,
    pub database_url: String,
    /// Bind address for the attachment blob server (architecture spec
    /// §7's attachment path). No blob server exists yet in M2a's turn
    /// loop -- this is read now so the manifest's env surface and this
    /// struct never drift, matching the coordinator.yaml comment's own
    /// "staked out, not built yet" note for the other four vars below.
    pub blob_bind: SocketAddr,
    /// Bind address for the admin REST API (architecture §8: login,
    /// `GET /admin/users`, `GET /v1/session`) -- a second axum listener
    /// alongside the gRPC `ChannelService` server, following the same
    /// `KUBECLAW_*` env-var pattern as every other bind address here.
    pub admin_bind: SocketAddr,
    /// Bind address for the workload gateway (spec §4.4): 9003, NOT 9002
    /// which is `admin_bind`. Reachable by workloads only through the
    /// broker's `kubeclaw-gateway` passthrough route.
    pub gateway_bind: SocketAddr,
    /// `KUBECLAW_METRICS_BIND`: when set, an opt-in plain-HTTP `GET /metrics` listener (unset or empty = none).
    pub metrics_bind: Option<SocketAddr>,
    /// Workload gateway limits and model allow-list (spec §4.4).
    pub gateway: crate::gateway::GatewayConfig,
    /// `KUBECLAW_JOB_RUNNER`: `kubernetes` (default) spawns tool Jobs; `none` builds no Kubernetes client and refuses
    /// every tool call (clusterless development).
    pub job_runner: JobRunnerKind,
    /// The Kubernetes namespace the coordinator itself runs in and spawns
    /// tool Jobs into (`K8sJobRunner::new`'s `namespace` argument). Empty only when `job_runner` is `none`.
    pub namespace: String,
    /// Path to the operator-authored broker catalog JSON -- the same
    /// ConfigMap-mounted file the broker itself reads, so the coordinator
    /// can resolve a tool's declared credential id to the `base_url_envs`
    /// it must set on the Job it spawns (`K8sJobRunner`'s own doc comment).
    pub catalog_path: PathBuf,
    /// Path to the shared signing `KeyRing` JSON (the same Secret-mounted
    /// file the broker loads) -- the coordinator mints its own workload
    /// tokens (LLM calls, tool Jobs) against this, never a live RPC to the
    /// broker to ask for one.
    pub keyring_path: PathBuf,
    /// The broker's own base URL, scoped to the `anthropic` catalog
    /// entry (e.g. `http://broker.<ns>.svc:8443/anthropic`) -- NOT the
    /// bare broker origin. Its bare origin (this value without the trailing
    /// `/anthropic`) is the base of EVERY LLM provider: each one appends
    /// `/<catalog entry><path>` (`KUBECLAW_LLM_PROVIDERS`, `llm::routing_config`),
    /// so callers must strip the trailing `/anthropic` before handing it
    /// over -- see `kubeclaw-coordinator`'s `main.rs`, which is the one
    /// place that seam is bridged.
    pub broker_anthropic_base_url: String,
    /// `KUBECLAW_BROKER_PROXY_URL` (docs/specs/2026-10-25-v2-https-proxy.md H12): the broker's proxy listener. `None` = tool Jobs get no `HTTPS_PROXY`.
    pub broker_proxy_url: Option<ProxyAuthority>,
    /// `KUBECLAW_EGRESS_PROFILES_PATH` (docs/specs/2026-10-26-v2-egress-profiles.md): the ConfigMap-mounted profiles
    /// file. `None` = no profiles (the feature is off). `from_env` loads it; a bad file aborts startup.
    pub egress_profiles_path: Option<PathBuf>,
    /// The loaded `egress_profiles_path` file; empty when the variable is unset.
    pub egress_profiles: std::sync::Arc<crate::egress::EgressProfiles>,
    /// The restricted-DNS Service's ClusterIP (`e2e/manifests/
    /// restricted-dns.yaml` pins one for exactly this reason). Every tool
    /// Job `K8sJobRunner` spawns needs this pinned, not discovered: the
    /// shared workload NetworkPolicy only permits DNS egress to this one
    /// address, never to the cluster's default kube-dns, so a Job with no
    /// explicit `dnsConfig` can never resolve `TOOL_BASE_URL`'s hostname at
    /// all (Task 10 review fix -- see `build_job_spec`'s `dns_ip` doc
    /// comment).
    /// Empty only when `job_runner` is `none`.
    pub restricted_dns_ip: String,
    /// A14 (docs/specs/2026-09-30-v2-tool-attachments.md): the
    /// coordinator's own image reference, threaded like
    /// `restricted_dns_ip` -- there is no apiserver self-lookup or
    /// downward-API env var for "what image am I running as", so the
    /// operator's manifest states it explicitly, pinned equal to the
    /// coordinator container's own `image:` field by an
    /// `e2e/tests/install_render.rs` guard. Required: a deployment
    /// with no value here cannot run any `needs_workspace: true` tool
    /// against an attachment-bearing turn, so it must fail at startup,
    /// not at first use. Empty only when `job_runner` is `none`.
    pub workspace_init_image: String,
    /// `KUBECLAW_TURN_MAX_SECONDS` (docs/specs/2026-10-05-v2-turn-control.md §10): the
    /// wall-clock bound of one turn, measured from turn start.
    pub turn_max: std::time::Duration,
    /// `KUBECLAW_APPROVAL_TIMEOUT_SECONDS` (default 120, 10..=3600): how long a tool-approval request stays pending.
    pub approval_timeout: std::time::Duration,
    /// `KUBECLAW_AGENT_RUN_APPROVAL_SECONDS` (default 3600, 60..=86400): how long a parked background run's approval request stays pending
    /// (clamped to the task's deadline). Separate from `approval_timeout`, which is sized for a user present in the turn.
    pub agent_run_approval: std::time::Duration,
    /// `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` (default 4000, `1000..=32768`, docs/specs/2026-11-09-v2-approval-args-ceiling.md): the
    /// largest canonical arguments, in bytes, an approval prompt may show; a gated call over it is refused `args_too_large`.
    pub approval_max_args_bytes: usize,
    /// `KUBECLAW_TURN_TOOL_CONCURRENCY` (default 4, `1..=8`, docs/specs/2026-11-08-v2-parallel-tool-calls.md section 5): how many
    /// opted-in tool calls of ONE turn may run at once. Per turn, not global; `1` runs every call one after another as before.
    pub turn_tool_concurrency: usize,
    /// `KUBECLAW_TOOL_RATIONALE` (`on|off`, default `on`, docs/specs/2026-11-21-v2-tool-call-rationale.md D13): whether every tool
    /// definition sent to the model carries the optional `kubeclaw_rationale` property. `off` stops injection only; stripping stays.
    pub tool_rationale: bool,
    /// `KUBECLAW_ACTIVITY` (`on|off`, default `on`, docs/specs/2026-11-27-v2-activity.md section 4.1): whether the in-process activity hub records turn events.
    pub activity: bool,
    /// `KUBECLAW_ACTIVITY_RETENTION_SECS` (`60..=3600`, default 900): how long an ended turn's activity entry is kept.
    pub activity_retention: std::time::Duration,
    /// `KUBECLAW_ROSTER_MAX_AGE_SECS` (`300..=86400`, default 1800, docs/specs/2026-11-27-v2-activity.md section 10): how long a
    /// conversation roster report grants member access to activity entries.
    pub roster_max_age: std::time::Duration,
    /// `KUBECLAW_TOOL_OUTPUT_MAX_BYTES` (`65536..=67108864`, default 8 MiB): the most log bytes the coordinator reads from a foreground
    /// tool Job; a longer log becomes the `tool output too large` result.
    pub tool_output_max_bytes: usize,
    /// `KUBECLAW_TOOL_OUTPUT_SCAN_BUDGET_MS` (`100..=10000`, default 2000): the time one tool result may take in the output-rule scan; an
    /// overrun withholds the result.
    pub tool_output_scan_budget: std::time::Duration,
    /// `KUBECLAW_PARKED_APPROVAL_NOTICES` (`true|false`, default `true`, docs/specs/2026-11-25-v2-parked-approval-notices.md A6): whether a
    /// parked background approval is announced in the run's conversation (with a code for `/deny`). `false` = no notices and no codes.
    pub parked_approval_notices: bool,
    /// `KUBECLAW_SELF_ERASE` (`true|false`, default `false`, docs/specs/2026-12-01-v2-data-governance.md 10): enables `/forget-me`, the channel command
    /// with which a user erases their own account data.
    pub self_erase: bool,
    /// `KUBECLAW_APPROVAL_NOTICE_ARGUMENTS` (`true|false`, default `false`, A3): whether the notice shows the canonical arguments and
    /// accepts `/approve CODE`.
    pub approval_notice_arguments: bool,
    /// `KUBECLAW_SANDBOX_EXEC` (`true|false`, default `false`, docs/specs/2026-11-26-v2-sandbox-exec.md): whether `kubeclaw/sandbox_exec`
    /// is offered at all. The sandbox admin routes work either way (operators can prepare).
    pub sandbox_exec: bool,
    /// `KUBECLAW_SANDBOX_WARM` (`true|false`, default `false`, docs/specs/2026-11-26-v2-warm-sandboxes.md): whether sandboxes with a
    /// `warm` block get a long-lived pod per conversation (also needs `KUBECLAW_SANDBOX_EXEC`); off, they run per call.
    pub sandbox_warm: bool,
    /// `KUBECLAW_SANDBOX_WARM_MAX_SECONDS` (default 3600, `300..=14400`): the ceiling of a warm pod's lifetime and of `warm.max_seconds`.
    pub sandbox_warm_max_seconds: u64,
    /// `KUBECLAW_SANDBOX_WARM_PER_PRINCIPAL` (default 2, `1..=10`): warm sandbox rows per principal, stopping ones included.
    pub sandbox_warm_per_principal: u32,
    /// `KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS` (default 86400, `300..=86400`): the ceiling of a task-scoped warm pod's lifetime and of
    /// `warm.max_seconds` for `scope: task`.
    pub sandbox_warm_task_max_seconds: u64,
    /// `KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL` (default 4, `1..=20`): task-scoped warm sandbox rows per principal, stopping ones included.
    pub sandbox_warm_task_per_principal: u32,
    /// `KUBECLAW_SANDBOX_WARM_TOTAL` (default 50, `1..=500`): warm sandbox rows in the deployment, stopping ones included.
    pub sandbox_warm_total: u32,
    /// `KUBECLAW_VOLUMES` (`true|false`, default `false`, docs/specs/2026-11-26-v2-managed-volumes.md V13): whether tools and sandboxes declaring `volumes`
    /// are offered and may mount managed volumes. The volume admin routes work either way (operators can prepare).
    pub volumes: bool,
    /// `KUBECLAW_TASK_NETWORK_POLICIES` (`true|false`, default `false`, docs/specs/2026-12-24-v2-task-target-scope.md): whether a scoped task's
    /// `network: profile` pods run under a coordinator-written per-task NetworkPolicy instead of being refused. Needs the deny list.
    pub task_network_policies: bool,
    /// `KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS` (comma-separated CIDRs, at most 64 entries) plus the built-in always-denied ranges, sorted and
    /// deduplicated: the ranges a per-task policy never allows. Parsed with the gate off too.
    pub task_network_policy_deny_cidrs: Vec<ipnet::IpNet>,
    /// `KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS` (comma-separated CIDRs, at most 64 entries, default empty; sorted and deduplicated, no built-in ranges):
    /// with the gate on, a task scope's `cidr` target must equal or lie inside one of these. Parsed with the gate off too.
    pub task_network_policy_allow_cidrs: Vec<ipnet::IpNet>,
    /// `KUBECLAW_VOLUME_MAX_MIB` (default 10240, `64..=1048576`, V3): the ceiling of a volume class's `size_mib`.
    pub volume_max_mib: u64,
    /// `KUBECLAW_VOLUME_PER_PRINCIPAL` (default 10, `1..=100`, V8): volume rows per principal, erasing ones included.
    pub volume_per_principal: u32,
    /// `KUBECLAW_VOLUME_PRINCIPAL_MAX_MIB` (default 20480, `64..=1048576`, V8): total `size_mib` of a principal's volume rows.
    pub volume_principal_max_mib: u64,
    /// `KUBECLAW_VOLUME_TOTAL` (default 500, `1..=10000`, V8): volume rows in the deployment, erasing ones included.
    pub volume_total: u32,
    /// `KUBECLAW_APPROVAL_UI_URL` (optional, A6): `https`, no query or fragment; notices link to `<url>#approval=<id>`.
    pub approval_ui_url: Option<String>,
    /// `KUBECLAW_AGENT_MAX_PER_TURN` (default 8, `1..=32`, docs/specs/2026-11-21-v2-subagents.md Q12): `run_agent` plus `start_agent` starts per turn.
    pub agent_max_per_turn: u32,
    /// `KUBECLAW_DB_MAX_CONNECTIONS` (default 10, `2..=100`): the main Postgres pool's size. The readiness checker holds one more
    /// connection outside this limit.
    pub db_max_connections: u32,
    /// `KUBECLAW_AGENT_MAX_DEADLINE_SECONDS` (default 3600, `30..=86400`): the clamp of a background run's `deadline_seconds`.
    pub agent_max_deadline_seconds: u64,
    /// `KUBECLAW_AGENT_MAX_BACKGROUND` (default 50, `1..=1000`): pending plus running background runs, all principals.
    pub agent_max_background: u32,
    /// `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL` (default 20, `1..=500`): running background tasks (capability tasks, background tool
    /// Jobs and subagent runs) one user may have at once.
    pub task_max_running_per_principal: u32,
    /// `KUBECLAW_AGENT_MAX_PER_TASK` (default 4, `1..=20`): running capability-started background runs one task may have.
    pub agent_max_per_task: u32,
    /// `KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS` (default 120, `120..=3600`): the operator ceiling of a capability's per-tool call timeout.
    pub capability_tool_timeout_max_seconds: u64,
    /// `KUBECLAW_AGENT_MAX_ITERATIONS` (default 25, `1..=100`): the ceiling of a run's iteration limit (`max_iterations` of its profile).
    pub agent_max_iterations: u32,
    /// `KUBECLAW_CAPABILITY_PARKED_PER_TASK` (default 1, `1..=4`): pending approvals of capability-started runs under one task.
    pub capability_parked_per_task: u32,
    /// `KUBECLAW_CAPABILITY_PARKED_PER_USER` (default 3, `1..=20`): pending approvals of capability-started runs of one user.
    pub capability_parked_per_user: u32,
    /// `KUBECLAW_CAPABILITY_PARKS_PER_HOUR` (default 10, `1..=100`): approvals of capability-started runs one user may raise per hour.
    pub capability_parks_per_hour: u32,
    /// `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` (default 3, `0..=10`, docs/specs/2026-11-23-v2-subagent-hardening.md D1): a `start_agent` from a
    /// turn whose chain depth is greater than this is refused.
    pub agent_max_chain_depth: u32,
    /// `KUBECLAW_AGENT_MAX_RUN_DEPTH` (default 1, `0..=1`, docs/specs/2026-11-24-v2-nested-agent-runs.md N2): how deep runs may nest; `0` turns nesting off.
    pub agent_max_run_depth: u32,
    /// `KUBECLAW_AGENT_RUN_API` (default false, docs/specs/2026-12-02-v2-agent-run-api.md section 5): the external agent-run API on the admin
    /// listener; also the startup ensure of the `kubeclaw-api` channel instance.
    pub agent_run_api: bool,
    /// `KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL` (default 5, `1..=20`): non-terminal API runs per user.
    pub agent_run_api_max_per_principal: u32,
    /// `KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS` (unset = no maximum, docs/specs/2026-12-05-v2-delegated-access.md D12): the longest life of a
    /// delegated-access grant; a grant created without an expiry gets now + this.
    pub access_grant_max_ttl_secs: Option<u64>,
    /// `KUBECLAW_MODEL_CONTEXT_WINDOWS` (default empty, D5): per-model context windows, `model=tokens` comma list. A model without an entry
    /// uses `KUBECLAW_CONTEXT_WINDOW_TOKENS`. Check with `validate_model_windows` once `KUBECLAW_MAX_OUTPUT_TOKENS` is known.
    pub model_windows: std::collections::HashMap<String, u32>,
    /// `KUBECLAW_LLM_PROVIDERS` and `KUBECLAW_MODEL_ROUTES` (docs/specs/2026-12-02-v2-multi-llm.md section 4): the model providers and which model each answers.
    pub llm: crate::llm::routing_config::LlmRouting,
    /// The `iss` value `OidcVerifier` requires an ID token to carry
    /// (spec §2). `None` when this deployment has no OIDC IdP configured --
    /// unlike the vars above, OIDC is not a precondition for the
    /// coordinator to start: local accounts alone are a valid deployment.
    pub oidc_issuer: Option<String>,
    /// `KUBECLAW_OIDC_CLOCK_SKEW_SECS`: the leeway applied to the `exp` of every OIDC ID token this coordinator verifies
    /// (default 60, `0..=300`). Installed process-wide by `apply_oidc_clock_skew` before any verifier is built.
    pub oidc_clock_skew_secs: u64,
    /// `KUBECLAW_HOOK_NOTICE_TICK_SECS` (test-only; default 10, `1..=60`): how often the hook-notice worker sweeps
    /// (`crate::hook_notice::TICK`). The e2e overlay shortens it so tests do not wait out a 10 s tick.
    pub hook_notice_tick_secs: u64,
    /// `KUBECLAW_RETENTION_AUDIT_DAYS` (default 0 = keep forever; else `7..=3650`): `authz_audit` rows older than this are deleted
    /// by the retention loop (docs/specs/2026-11-29-v2-retention.md T2).
    pub retention_audit_days: u32,
    /// `KUBECLAW_RETENTION_OUTBOX_DAYS` (default 30; 0 = keep forever; else `1..=3650`): finished rows of the lifecycle and task-event
    /// outboxes older than this are deleted (T3).
    pub retention_outbox_days: u32,
    /// `KUBECLAW_RETENTION_TASK_RESULT_DAYS` (default 0 = keep forever; else `1..=3650`): the `result_content` of undeliverable and
    /// refused tasks ended longer ago than this is cleared (T4).
    pub retention_task_result_days: u32,
    /// `KUBECLAW_RETENTION_AGENT_RUN_DAYS` (default 0 = keep forever; else `1..=3650`): terminal agent runs ended longer ago than this
    /// are deleted (T5).
    pub retention_agent_run_days: u32,
    /// `KUBECLAW_RETENTION_TURN_DAYS` (default 30; 0 = keep forever; else `1..=3650`): ended `turn` rows older than this are deleted
    /// (docs/specs/2026-11-30-v2-durable-turns.md T12).
    pub retention_turn_days: u32,
    /// `KUBECLAW_RETENTION_USAGE_DAYS` (default 90; 0 = keep forever; else `1..=3650`): `llm_usage` ledger rows older than this are deleted
    /// (docs/specs/2026-12-01-v2-usage-budgets.md D23').
    pub retention_usage_days: u32,
    /// `KUBECLAW_RETENTION_USAGE_DAILY_DAYS` (default 400; 0 = keep forever; else `32..=3650`, so a whole month's budget is never cut):
    /// `llm_usage_daily` rollup rows older than this are deleted.
    pub retention_usage_daily_days: u32,
    /// `KUBECLAW_RETENTION_CONVERSATION_DAYS` (default 0 = keep; else `1..=3650`): the deployment default idle age after which a
    /// conversation is erased as a whole; a channel instance's `conversation_retention_days` overrides it
    /// (docs/specs/2026-12-01-v2-data-governance.md D4).
    pub retention_conversation_days: u32,
    /// `KUBECLAW_EGRESS_EVENT_RETENTION_DAYS` (default 30; 0 = keep forever; else `1..=3650`): `egress_event` rows whose `last_seen`, and
    /// `egress_workload` rows whose `created_at`, are older than this are deleted (docs/specs/2026-12-09-v2-egress-visibility.md V7).
    pub retention_egress_event_days: u32,
    /// `KUBECLAW_EGRESS_TAG_GRACE_MS` (default 1500, `0..=10000`): how long a failed tool call that declares egress waits for the broker's
    /// refusal events before it is tagged (docs/specs/2026-12-09-v2-egress-visibility.md V8). 0 = one query, no wait.
    pub egress_tag_grace: std::time::Duration,
    /// `KUBECLAW_MODEL_PRICES` (unset or empty = no prices): USD per million tokens by model id, parsed strictly
    /// (`crate::usage::ModelPrices::parse`). A model without a price is recorded with a NULL cost.
    pub model_prices: crate::usage::ModelPrices,
    /// `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS` (default 900; `0..=86400`; `0` = never resume): a queued inbound turn row found after a
    /// coordinator restart is resumed only when it was admitted within this many seconds, else it ends `expired`
    /// (docs/specs/2026-11-30-v2-durable-turns.md T6).
    pub turn_recovery_max_age_secs: u64,
    /// `KUBECLAW_TURN_MAX_RESUMES` (default 3; `0..=10`; `0` = today's behaviour: every `running` row found at startup ends
    /// `interrupted`): how many times one turn is continued from its durable transcript after a coordinator restart
    /// (docs/specs/2026-12-01-v2-turn-resume.md).
    pub turn_max_resumes: u32,
    /// `KUBECLAW_TURN_RESUME_MAX_AGE_SECS` (default 3600; `60..=86400`): a `running` row whose `lease_until` is older than this at
    /// startup is not resumed (`interrupted`).
    pub turn_resume_max_age_secs: u64,
    /// Test hook (no environment variable; default `true`): `open_database` takes the Postgres singleton lock before migrating and
    /// `serve` runs the `singleton_lock` loop (docs/specs/2026-12-02-v2-runtime-safety.md section 1). Production always has it on.
    #[doc(hidden)]
    pub singleton_lock: bool,
    /// `KUBECLAW_COORDINATOR_MODE` (`single` default | `active`).
    pub mode: CoordinatorMode,
    /// `KUBECLAW_COORDINATOR_LEADER_POLL_MS` (default 2000, `500..=10000`): how often a replica tries the leader lock.
    pub leader_poll: std::time::Duration,
    /// `KUBECLAW_COORDINATOR_SIGNAL_POLL_MS` (hidden test hook; default 2000, `500..=10000`): the poll period of the signal bus consumers that poll at 2 s.
    pub signal_poll: std::time::Duration,
    /// `KUBECLAW_UNSTABLE_RECOVERY_TICK_MS` (hidden; honoured only with `KUBECLAW_UNSTABLE_TEST_HOOKS=1`; `100..=60000`): how often the
    /// `turn_recovery` loop ticks. Default 30000 in single mode and 5000 in active mode (HA R3); a tick shorter than 30 s runs a
    /// claim-only pass, the full pass (claim plus orphan sweep) staying at 30 s.
    pub recovery_tick: std::time::Duration,
    /// `KUBECLAW_UNSTABLE_BINARY_VERSION` (hidden; honoured only with `KUBECLAW_UNSTABLE_TEST_HOOKS=1`): replaces the crate version in the replica
    /// row, so a process test can run an "old" binary.
    pub binary_version: Option<String>,

    /// `KUBECLAW_RETENTION_TICK_SECS` (`1..=3600`): both the initial delay and the period of the retention loop. `None` (unset):
    /// 300 s initial delay, 3600 s period. A short period only makes passes more frequent; the batch limits are unchanged.
    pub retention_tick_secs: Option<u64>,
    /// `KUBECLAW_TASK_EVENT_TICK_SECS` (test-only; default 5, `1..=60`): how often the `kubeclaw.on_task_complete` worker sweeps
    /// `task_event_outbox` (`crate::task::events::TASK_EVENT_TICK`).
    pub task_event_tick_secs: u64,
    /// `KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS` (test-only; default 30, `1..=300`): the capability prober's base interval
    /// (`crate::capability::probe::ProbeConfig::interval`; the +-20% jitter still applies).
    pub capability_probe_interval_secs: u64,
    /// The `aud` value `OidcVerifier` requires -- the OIDC client id this
    /// deployment's web adapter authenticates as.
    pub oidc_audience: Option<String>,
    /// The full broker-fronted URL for the operator's `credential_ref:
    /// None` passthrough catalog entry that fronts the IdP's JWKS endpoint
    /// (spec §3: the coordinator has no internet egress, so this goes
    /// through the broker, never straight to the IdP). Already scoped to
    /// the catalog entry and the JWKS path both -- `OidcVerifier` GETs it
    /// directly, the same "pre-scoped, append nothing further" convention
    /// `broker_anthropic_base_url` documents above for its own suffix.
    pub broker_oidc_jwks_url: Option<String>,
    /// The verifier the ADMIN surface uses for `Credentials::Oidc` (#12): its
    /// own audience, so an ID token minted for a channel adapter is never also
    /// an admin login. `None` (admin OIDC login disabled, fail closed) unless
    /// `KUBECLAW_ADMIN_OIDC_AUDIENCE` is set; see `AdminOidcConfig::from_lookup`.
    pub admin_oidc: Option<AdminOidcConfig>,
    /// The broker-fronted URL for the operator's `matrix-verify` catalog
    /// entry (M2d spec §4/M5) -- `MatrixVerifier` GETs
    /// `_matrix/client/v3/rooms/{room}/event/{event_id}` under this, never
    /// straight at a homeserver (the coordinator has no internet egress,
    /// same reasoning as `broker_oidc_jwks_url`). `None` when this
    /// deployment has no Matrix channel configured -- unlike the OIDC vars,
    /// this is a single value, not a three-var group, since nothing else
    /// depends on it.
    pub broker_matrix_verify_url: Option<String>,
    /// The broker's bare base URL (e.g. `http://broker.<ns>.svc:8443`),
    /// NOT scoped to any one catalog entry -- unlike
    /// `broker_matrix_verify_url`, `SignedWebhookVerifier::verify` appends
    /// a per-channel-INSTANCE entry id (`/verify/{entry_id}`) that varies
    /// per call, so this cannot be pre-scoped the way Matrix's single,
    /// hardcoded catalog id can be. `None` when this deployment has no
    /// `signed_webhook` channel configured -- a channel manifest declaring
    /// that scheme is refused in that case, the same fail-closed rule
    /// `broker_matrix_verify_url: None` already enforces for `matrix_event`.
    pub broker_verify_base_url: Option<String>,
    /// G5c background-job knobs (`KUBECLAW_BACKGROUND_*`).
    pub background: BackgroundConfig,
    /// Optional TLS on the gRPC (9000), blob (9001) and admin (9002)
    /// listeners (`KUBECLAW_LISTENER_TLS_CERT_FILE` + `_KEY_FILE`). `None` =
    /// plaintext, the default (docs/INSTALL.md lists the mitigations).
    pub listener_tls: Option<ListenerTlsFiles>,
    /// `KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS`: the longest TTL a channel tunnel/broker token may be minted or
    /// renewed with (default 86400, minimum 60).
    pub channel_token_max_ttl_secs: u64,
}

/// Paths of the PEM certificate chain and private key for listener TLS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerTlsFiles {
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
}

impl ListenerTlsFiles {
    /// Both variables or neither: one alone is a startup error (a half
    /// configured TLS listener must never silently fall back to plaintext).
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> anyhow::Result<Option<Self>> {
        let cert = lookup("KUBECLAW_LISTENER_TLS_CERT_FILE").filter(|v| !v.is_empty());
        let key = lookup("KUBECLAW_LISTENER_TLS_KEY_FILE").filter(|v| !v.is_empty());
        match (cert, key) {
            (None, None) => Ok(None),
            (Some(c), Some(k)) => Ok(Some(Self {
                cert_file: c.into(),
                key_file: k.into(),
            })),
            _ => anyhow::bail!(
                "KUBECLAW_LISTENER_TLS_CERT_FILE and KUBECLAW_LISTENER_TLS_KEY_FILE must be set together (or both unset for plaintext)"
            ),
        }
    }
}

/// Manual `Debug`, not derived: `database_url` is a Postgres DSN that
/// normally carries a password (Task 10 fix). No call site logs this via
/// `{:?}` today, but a derived `Debug` would silently start leaking it the
/// moment one did -- insurance now is cheaper than an incident later.
impl std::fmt::Debug for CoordinatorConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoordinatorConfig")
            .field("grpc_bind", &self.grpc_bind)
            .field("database_url", &"<redacted>")
            .field("blob_bind", &self.blob_bind)
            .field("admin_bind", &self.admin_bind)
            .field("gateway_bind", &self.gateway_bind)
            .field("metrics_bind", &self.metrics_bind)
            .field("gateway", &self.gateway)
            .field("job_runner", &self.job_runner)
            .field("namespace", &self.namespace)
            .field("catalog_path", &self.catalog_path)
            .field("keyring_path", &self.keyring_path)
            .field("broker_anthropic_base_url", &self.broker_anthropic_base_url)
            .field("broker_proxy_url", &self.broker_proxy_url)
            .field("egress_profiles_path", &self.egress_profiles_path)
            .field("restricted_dns_ip", &self.restricted_dns_ip)
            .field("workspace_init_image", &self.workspace_init_image)
            .field("turn_max", &self.turn_max)
            .field("approval_timeout", &self.approval_timeout)
            .field("agent_run_approval", &self.agent_run_approval)
            .field("approval_max_args_bytes", &self.approval_max_args_bytes)
            .field("turn_tool_concurrency", &self.turn_tool_concurrency)
            .field("agent_max_per_turn", &self.agent_max_per_turn)
            .field("db_max_connections", &self.db_max_connections)
            .field("agent_max_deadline_seconds", &self.agent_max_deadline_seconds)
            .field("agent_max_background", &self.agent_max_background)
            .field("task_max_running_per_principal", &self.task_max_running_per_principal)
            .field("agent_max_per_task", &self.agent_max_per_task)
            .field("capability_tool_timeout_max_seconds", &self.capability_tool_timeout_max_seconds)
            .field("agent_max_iterations", &self.agent_max_iterations)
            .field("capability_parked_per_task", &self.capability_parked_per_task)
            .field("capability_parked_per_user", &self.capability_parked_per_user)
            .field("capability_parks_per_hour", &self.capability_parks_per_hour)
            .field("agent_max_chain_depth", &self.agent_max_chain_depth)
            .field("agent_max_run_depth", &self.agent_max_run_depth)
            .field("agent_run_api", &self.agent_run_api)
            .field("agent_run_api_max_per_principal", &self.agent_run_api_max_per_principal)
            .field("access_grant_max_ttl_secs", &self.access_grant_max_ttl_secs)
            .field("model_windows", &self.model_windows)
            .field("llm", &self.llm)
            .field("tool_rationale", &self.tool_rationale)
            .field("activity", &self.activity)
            .field("activity_retention", &self.activity_retention)
            .field("roster_max_age", &self.roster_max_age)
            .field("tool_output_max_bytes", &self.tool_output_max_bytes)
            .field("tool_output_scan_budget", &self.tool_output_scan_budget)
            .field("parked_approval_notices", &self.parked_approval_notices)
            .field("self_erase", &self.self_erase)
            .field("approval_notice_arguments", &self.approval_notice_arguments)
            .field("sandbox_exec", &self.sandbox_exec)
            .field("sandbox_warm", &self.sandbox_warm)
            .field("sandbox_warm_max_seconds", &self.sandbox_warm_max_seconds)
            .field("sandbox_warm_per_principal", &self.sandbox_warm_per_principal)
            .field("sandbox_warm_task_max_seconds", &self.sandbox_warm_task_max_seconds)
            .field("sandbox_warm_task_per_principal", &self.sandbox_warm_task_per_principal)
            .field("sandbox_warm_total", &self.sandbox_warm_total)
            .field("volumes", &self.volumes)
            .field("task_network_policies", &self.task_network_policies)
            .field("task_network_policy_deny_cidrs", &self.task_network_policy_deny_cidrs)
            .field("task_network_policy_allow_cidrs", &self.task_network_policy_allow_cidrs)
            .field("volume_max_mib", &self.volume_max_mib)
            .field("volume_per_principal", &self.volume_per_principal)
            .field("volume_principal_max_mib", &self.volume_principal_max_mib)
            .field("volume_total", &self.volume_total)
            .field("approval_ui_url", &self.approval_ui_url)
            .field("oidc_issuer", &self.oidc_issuer)
            .field("oidc_clock_skew_secs", &self.oidc_clock_skew_secs)
            .field("hook_notice_tick_secs", &self.hook_notice_tick_secs)
            .field("retention_audit_days", &self.retention_audit_days)
            .field("retention_outbox_days", &self.retention_outbox_days)
            .field("retention_task_result_days", &self.retention_task_result_days)
            .field("retention_agent_run_days", &self.retention_agent_run_days)
            .field("retention_turn_days", &self.retention_turn_days)
            .field("retention_usage_days", &self.retention_usage_days)
            .field("retention_usage_daily_days", &self.retention_usage_daily_days)
            .field("retention_conversation_days", &self.retention_conversation_days)
            .field("retention_egress_event_days", &self.retention_egress_event_days)
            .field("egress_tag_grace", &self.egress_tag_grace)
            .field("model_prices", &self.model_prices)
            .field("turn_recovery_max_age_secs", &self.turn_recovery_max_age_secs)
            .field("turn_max_resumes", &self.turn_max_resumes)
            .field("turn_resume_max_age_secs", &self.turn_resume_max_age_secs)
            .field("singleton_lock", &self.singleton_lock)
            .field("mode", &self.mode)
            .field("leader_poll", &self.leader_poll)
            .field("signal_poll", &self.signal_poll)
            .field("recovery_tick", &self.recovery_tick)
            .field("binary_version", &self.binary_version)
            .field("retention_tick_secs", &self.retention_tick_secs)
            .field("task_event_tick_secs", &self.task_event_tick_secs)
            .field("capability_probe_interval_secs", &self.capability_probe_interval_secs)
            .field("oidc_audience", &self.oidc_audience)
            .field("broker_oidc_jwks_url", &self.broker_oidc_jwks_url)
            .field("admin_oidc", &self.admin_oidc)
            .field("broker_matrix_verify_url", &self.broker_matrix_verify_url)
            .field("broker_verify_base_url", &self.broker_verify_base_url)
            .field("background", &self.background)
            .field("listener_tls", &self.listener_tls)
            .finish()
    }
}

/// Where tool Jobs run (`KUBECLAW_JOB_RUNNER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobRunnerKind {
    Kubernetes,
    /// No Kubernetes client at all: every tool call is refused and the workload-identity exchange fails closed.
    None,
}

impl JobRunnerKind {
    fn parse(v: Option<&str>) -> anyhow::Result<Self> {
        match v {
            None | Some("kubernetes") => Ok(Self::Kubernetes),
            Some("none") => Ok(Self::None),
            Some(other) => anyhow::bail!(
                "KUBECLAW_JOB_RUNNER must be one of: kubernetes, none (got {other:?})"
            ),
        }
    }
}

/// `KUBECLAW_BROKER_ANTHROPIC_BASE_URL` must be the broker's `anthropic` catalog entry, e.g. `http://broker:8443/anthropic`.
/// Returns the value normalised to end in exactly `/anthropic` (one trailing slash trimmed), which is what `main`'s
/// `strip_suffix("/anthropic")` relies on. A query or fragment is refused: it would land mid-path once the suffix is appended.
fn normalize_anthropic_base_url(v: &str) -> anyhow::Result<String> {
    let trimmed = v.strip_suffix('/').unwrap_or(v);
    let ok = reqwest::Url::parse(trimmed)
        .map(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.host_str().is_some()
                && u.query().is_none()
                && u.fragment().is_none()
                && u.path().ends_with("/anthropic")
        })
        .unwrap_or(false);
    anyhow::ensure!(
        ok,
        "KUBECLAW_BROKER_ANTHROPIC_BASE_URL must be an http(s) URL whose path ends in /anthropic, with no query or fragment, e.g. http://broker:8443/anthropic (got {v:?})"
    );
    Ok(trimmed.to_string())
}

/// Longest `KUBECLAW_EGRESS_TAG_GRACE_MS`.
pub const MAX_EGRESS_TAG_GRACE_MS: u64 = 10_000;

/// `KUBECLAW_EGRESS_TAG_GRACE_MS`: unset or empty = 1500 ms; else digits in `0..=10000`.
pub fn parse_egress_tag_grace(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<std::time::Duration> {
    let Some(raw) = raw else { return Ok(std::time::Duration::from_millis(1500)) };
    let bad = || anyhow::anyhow!("KUBECLAW_EGRESS_TAG_GRACE_MS must be an integer between 0 and {MAX_EGRESS_TAG_GRACE_MS}, got {raw:?}");
    let s = raw.to_str().ok_or_else(bad)?;
    if s.is_empty() {
        return Ok(std::time::Duration::from_millis(1500));
    }
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let n: u64 = s.parse().map_err(|_| bad())?;
    if n > MAX_EGRESS_TAG_GRACE_MS {
        return Err(bad());
    }
    Ok(std::time::Duration::from_millis(n))
}

/// `KUBECLAW_EGRESS_PROFILES_PATH`: unset = no profiles. A set-but-empty value is a startup error: silently turning a
/// security control off because of a typo is worse than refusing to start.
pub fn parse_egress_profiles_path(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<Option<PathBuf>> {
    match raw {
        None => Ok(None),
        Some(r) if r.is_empty() => anyhow::bail!(
            "KUBECLAW_EGRESS_PROFILES_PATH is set but empty; unset it to run without egress profiles, or give the \
             path of the mounted profiles file"
        ),
        Some(r) => Ok(Some(PathBuf::from(r))),
    }
}

/// `host:port` of the broker's proxy listener (`KUBECLAW_BROKER_PROXY_URL`, docs/specs/2026-10-25-v2-https-proxy.md H12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyAuthority {
    pub host: String,
    pub port: u16,
}

impl std::fmt::Display for ProxyAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

/// `KUBECLAW_BROKER_PROXY_URL`: scheme `http`, a host, an EXPLICIT port (hand-parsed: `url::Url` drops `:80`), no userinfo,
/// path empty or `/`, no query or fragment. Unset = `None` (no injection); anything else invalid is a startup error.
pub fn parse_broker_proxy_url(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<Option<ProxyAuthority>> {
    let Some(raw) = raw else { return Ok(None) };
    let bad = || {
        anyhow::anyhow!(
            "KUBECLAW_BROKER_PROXY_URL must be http://<host>:<port> with no userinfo, path or query, e.g. http://broker.kubeclaw.svc.cluster.local:8443 (got {raw:?})"
        )
    };
    let s = raw.to_str().ok_or_else(bad)?;
    let rest = s.strip_prefix("http://").ok_or_else(bad)?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.is_empty() || rest.contains(['/', '?', '#', '@', '[', ']', ' ']) {
        return Err(bad());
    }
    let (host, port) = rest.rsplit_once(':').ok_or_else(bad)?;
    // Every dot-separated label is non-empty, from [A-Za-z0-9-], and does not start or end with '-'.
    let host_ok = host.split('.').all(|l| {
        !l.is_empty()
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    });
    let port_ok = !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    if !(host_ok && port_ok) {
        return Err(bad());
    }
    let port: u16 = port.parse().map_err(|_| bad())?;
    if port == 0 {
        return Err(bad());
    }
    Ok(Some(ProxyAuthority { host: host.to_string(), port }))
}

/// H12/T15: one startup WARN when the catalog has `public` or `tcp` entries but no proxy URL is configured (tool Jobs
/// then get no `HTTPS_PROXY` and no `KUBECLAW_PROXY_HOSTPORT`; path addressing of public entries still works).
pub fn proxy_unset_warning(catalog: &kubeclaw_broker::Catalog, proxy: &Option<ProxyAuthority>) -> Option<String> {
    if proxy.is_some() {
        return None;
    }
    let ids: Vec<&str> = catalog
        .entries
        .iter()
        .filter(|e| {
            matches!(
                e.destination,
                kubeclaw_broker::Destination::Public { .. } | kubeclaw_broker::Destination::Tcp { .. }
            )
        })
        .map(|e| e.id.as_str())
        .collect();
    (!ids.is_empty()).then(|| {
        format!(
            "KUBECLAW_BROKER_PROXY_URL is unset but the catalog has public or tcp entries {ids:?}: tool Jobs get no HTTPS_PROXY and no KUBECLAW_PROXY_HOSTPORT, so stock clients (curl, git, pip, ssh via ProxyCommand) cannot reach them; set it to the broker's http://<host>:<port> to enable"
        )
    })
}

impl CoordinatorConfig {
    /// The binary's startup load: `from_env`, then installs `oidc_clock_skew_secs` as the process-wide OIDC `exp` leeway. It must run
    /// before any `OidcVerifier` is built (verifiers read the value at construction); the binary calls only this, never `from_env`.
    pub fn load() -> anyhow::Result<Self> {
        let config = Self::from_env()?;
        crate::auth::set_clock_skew_leeway(config.oidc_clock_skew_secs);
        Ok(config)
    }

    /// The models an agent profile's `model` may name besides the coordinator model: `KUBECLAW_GATEWAY_ALLOWED_MODELS` followed by every
    /// routed model (`KUBECLAW_MODEL_ROUTES`), fallback primary and fallback target (`KUBECLAW_MODEL_FALLBACKS`) not already listed. One list feeds the admin PUT check, run admission and the tool offer.
    pub fn profile_allowed_models(&self) -> Vec<String> {
        let mut out = self.gateway.allowed_models.clone();
        out.extend(self.llm.models().into_iter().filter(|m| !self.gateway.allowed_models.contains(m)));
        out
    }

    /// The namespace the admin API reports and acts in: `KUBECLAW_NAMESPACE`, or the default when unset.
    pub fn admin_namespace(&self) -> String {
        if self.namespace.is_empty() {
            crate::admin::DEFAULT_KUBECLAW_NAMESPACE.to_string()
        } else {
            self.namespace.clone()
        }
    }

    /// Every catalog entry id the coordinator itself spends a credential of: `anthropic` first, the LLM provider entries, then the gateway
    /// chat and embeddings upstreams; deduplicated. The admin registration warning ("bypasses accounting") reads it.
    pub fn llm_credential_ids(&self) -> Vec<String> {
        let gateway = self.gateway.embeddings.iter().chain(self.gateway.chat.iter()).map(|u| u.upstream.clone());
        let mut out: Vec<String> = Vec::new();
        for id in self.llm.entry_ids().into_iter().chain(gateway) {
            if !out.contains(&id) {
                out.push(id);
            }
        }
        out
    }

    /// The process environment as the config source.
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(&|k| std::env::var_os(k))
    }

    /// Builds the config from `lookup` (a variable name to its raw value). Nothing in here reads the process environment: `from_env`
    /// passes `std::env::var_os`, tests pass a map. A string setting whose value is not UTF-8 reads as unset, as `std::env::var(..).ok()` did.
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> anyhow::Result<Self> {
        let var = |k: &str| -> Result<String, ()> { lookup(k).and_then(|v| v.into_string().ok()).ok_or(()) };
        let (grpc_bind, blob_bind, admin_bind, gateway_bind, database_url) = parse_binds(&var)?;
        let (mode, leader_poll, recovery_tick, binary_version, signal_poll) = ReplicaSettings::from_lookup(lookup)?;
        let metrics_bind = match var("KUBECLAW_METRICS_BIND") {
            Ok(v) if !v.is_empty() => Some(
                v.parse()
                    .map_err(|e| anyhow::anyhow!("KUBECLAW_METRICS_BIND must be a socket address: {e}"))?,
            ),
            _ => None,
        };
        let gateway = crate::gateway::GatewayConfig::from_lookup(|k| var(k).ok())?;
        let job_runner =
            JobRunnerKind::parse(var("KUBECLAW_JOB_RUNNER").ok().as_deref())?;
        // These three only matter to `K8sJobRunner`; with no job runner they are optional.
        let k8s_var = |name: &str| match var(name) {
            Ok(v) => Ok(v),
            Err(_) if job_runner == JobRunnerKind::None => Ok(String::new()),
            Err(_) => Err(anyhow::anyhow!("{name} must be set")),
        };
        let namespace = k8s_var("KUBECLAW_NAMESPACE")?;
        let catalog_path = var("KUBECLAW_CATALOG_PATH")
            .map_err(|_| anyhow::anyhow!("KUBECLAW_CATALOG_PATH must be set"))?
            .into();
        let keyring_path = var("KUBECLAW_KEYRING_PATH")
            .map_err(|_| anyhow::anyhow!("KUBECLAW_KEYRING_PATH must be set"))?
            .into();
        let broker_anthropic_base_url = var("KUBECLAW_BROKER_ANTHROPIC_BASE_URL")
            .map_err(|_| anyhow::anyhow!("KUBECLAW_BROKER_ANTHROPIC_BASE_URL must be set"))?;
        let broker_anthropic_base_url = normalize_anthropic_base_url(&broker_anthropic_base_url)?;
        let broker_proxy_url = parse_broker_proxy_url(lookup("KUBECLAW_BROKER_PROXY_URL").as_deref())?;
        let egress_profiles_path =
            parse_egress_profiles_path(lookup("KUBECLAW_EGRESS_PROFILES_PATH").as_deref())?;
        let egress_profiles = std::sync::Arc::new(match &egress_profiles_path {
            Some(path) => crate::egress::EgressProfiles::load(path)?,
            None => crate::egress::EgressProfiles::default(),
        });
        let restricted_dns_ip = k8s_var("KUBECLAW_RESTRICTED_DNS_IP")?;
        let workspace_init_image = k8s_var("KUBECLAW_WORKSPACE_INIT_IMAGE")?;
        // Optional as a group, matching `Credentials::Oidc` being an
        // optional credential type: a deployment with no OIDC IdP simply
        // never wires an `OidcVerifier`, and must still start.
        let oidc_issuer = var("KUBECLAW_OIDC_ISSUER").ok();
        let oidc_clock_skew_secs = parse_oidc_clock_skew(lookup("KUBECLAW_OIDC_CLOCK_SKEW_SECS").as_deref())?;
        let hook_notice_tick_secs =
            parse_hook_notice_tick(lookup("KUBECLAW_HOOK_NOTICE_TICK_SECS").as_deref())?;
        let [retention_audit_days, retention_outbox_days, retention_task_result_days, retention_agent_run_days, retention_turn_days, retention_usage_days] =
            parse_retention_windows(lookup)?;
        let retention_usage_daily_days = parse_retention_usage_daily_days(lookup("KUBECLAW_RETENTION_USAGE_DAILY_DAYS").as_deref())?;
        let retention_conversation_days = parse_retention_days("KUBECLAW_RETENTION_CONVERSATION_DAYS", lookup("KUBECLAW_RETENTION_CONVERSATION_DAYS").as_deref(), 0, 1, 3650)?;
        let model_prices = parse_model_prices(lookup("KUBECLAW_MODEL_PRICES").as_deref())?;
        let turn_recovery_max_age_secs = parse_bounded_seconds("KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS", lookup("KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS").as_deref(), 900, 0, 86400)?;
        let turn_max_resumes = parse_bounded_seconds("KUBECLAW_TURN_MAX_RESUMES", lookup("KUBECLAW_TURN_MAX_RESUMES").as_deref(), 3, 0, 10)? as u32;
        let turn_resume_max_age_secs = parse_bounded_seconds("KUBECLAW_TURN_RESUME_MAX_AGE_SECS", lookup("KUBECLAW_TURN_RESUME_MAX_AGE_SECS").as_deref(), 3600, 60, 86400)?;
        let retention_tick_secs = parse_retention_tick(lookup("KUBECLAW_RETENTION_TICK_SECS").as_deref())?;
        let task_event_tick_secs =
            parse_task_event_tick(lookup("KUBECLAW_TASK_EVENT_TICK_SECS").as_deref())?;
        let capability_probe_interval_secs =
            parse_capability_probe_interval(lookup("KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS").as_deref())?;
        let oidc_audience = var("KUBECLAW_OIDC_AUDIENCE").ok();
        let broker_oidc_jwks_url = var("KUBECLAW_BROKER_OIDC_JWKS_URL").ok();
        let admin_oidc = AdminOidcConfig::from_lookup(
            |k| var(k).ok(),
            oidc_issuer.as_deref(),
            oidc_audience.as_deref(),
            broker_oidc_jwks_url.as_deref(),
        )?;
        // Optional on its own, not grouped with anything: a deployment with
        // no Matrix channel configured simply never wires a
        // `MatrixVerifier`, and must still start.
        let broker_matrix_verify_url = var("KUBECLAW_BROKER_MATRIX_VERIFY_URL").ok();
        // Optional on its own, matching `broker_matrix_verify_url`: a
        // deployment with no `signed_webhook` channel configured simply
        // never wires a `SignedWebhookVerifier`, and must still start.
        let broker_verify_base_url = var("KUBECLAW_BROKER_VERIFY_BASE_URL").ok();
        let turn_max = parse_turn_max(lookup("KUBECLAW_TURN_MAX_SECONDS").as_deref())?;
        let approval_timeout = parse_approval_timeout(lookup("KUBECLAW_APPROVAL_TIMEOUT_SECONDS").as_deref())?;
        let agent_run_approval = parse_agent_run_approval(lookup("KUBECLAW_AGENT_RUN_APPROVAL_SECONDS").as_deref())?;
        let approval_max_args_bytes = parse_approval_max_args_bytes(lookup("KUBECLAW_APPROVAL_MAX_ARGS_BYTES").as_deref())?;
        let turn_tool_concurrency =
            parse_turn_tool_concurrency(lookup("KUBECLAW_TURN_TOOL_CONCURRENCY").as_deref())?;
        let tool_rationale = parse_tool_rationale(lookup("KUBECLAW_TOOL_RATIONALE").as_deref())?;
        let activity = parse_activity(lookup("KUBECLAW_ACTIVITY").as_deref())?;
        let activity_retention = parse_activity_retention(lookup("KUBECLAW_ACTIVITY_RETENTION_SECS").as_deref())?;
        let roster_max_age = parse_roster_max_age(lookup("KUBECLAW_ROSTER_MAX_AGE_SECS").as_deref())?;
        let tool_output_max_bytes = parse_tool_output_max_bytes(lookup("KUBECLAW_TOOL_OUTPUT_MAX_BYTES").as_deref())?;
        let tool_output_scan_budget =
            parse_tool_output_scan_budget(lookup("KUBECLAW_TOOL_OUTPUT_SCAN_BUDGET_MS").as_deref())?;
        let self_erase = parse_true_false("KUBECLAW_SELF_ERASE", lookup("KUBECLAW_SELF_ERASE").as_deref(), false)?;
        let parked_approval_notices =
            parse_true_false("KUBECLAW_PARKED_APPROVAL_NOTICES", lookup("KUBECLAW_PARKED_APPROVAL_NOTICES").as_deref(), true)?;
        let approval_notice_arguments =
            parse_true_false("KUBECLAW_APPROVAL_NOTICE_ARGUMENTS", lookup("KUBECLAW_APPROVAL_NOTICE_ARGUMENTS").as_deref(), false)?;
        let sandbox_exec = parse_true_false("KUBECLAW_SANDBOX_EXEC", lookup("KUBECLAW_SANDBOX_EXEC").as_deref(), false)?;
        let sandbox_warm = parse_true_false("KUBECLAW_SANDBOX_WARM", lookup("KUBECLAW_SANDBOX_WARM").as_deref(), false)?;
        let sandbox_warm_max_seconds = parse_bounded_seconds(
            "KUBECLAW_SANDBOX_WARM_MAX_SECONDS",
            lookup("KUBECLAW_SANDBOX_WARM_MAX_SECONDS").as_deref(),
            DEFAULT_SANDBOX_WARM_MAX_SECONDS,
            300,
            14_400,
        )?;
        let (sandbox_warm_per_principal, sandbox_warm_total, sandbox_warm_task_max_seconds, sandbox_warm_task_per_principal) =
            parse_warm_pod_caps(lookup)?;
        let volumes = parse_true_false("KUBECLAW_VOLUMES", lookup("KUBECLAW_VOLUMES").as_deref(), false)?;
        let (volume_max_mib, volume_per_principal, volume_principal_max_mib, volume_total) = parse_volume_limits(lookup)?;
        let (task_network_policies, task_network_policy_deny_cidrs, task_network_policy_allow_cidrs) = parse_task_network_policy(lookup)?;
        let approval_ui_url = parse_approval_ui_url(lookup("KUBECLAW_APPROVAL_UI_URL").as_deref())?;
        let db_max_connections = parse_db_max_connections(lookup("KUBECLAW_DB_MAX_CONNECTIONS").as_deref())?;
        let agent_max_per_turn = parse_agent_max_per_turn(lookup("KUBECLAW_AGENT_MAX_PER_TURN").as_deref())?;
        let agent_max_deadline_seconds = parse_agent_max_deadline_seconds(lookup("KUBECLAW_AGENT_MAX_DEADLINE_SECONDS").as_deref())?;
        let (agent_max_background, agent_max_per_task, capability_tool_timeout_max_seconds, agent_max_iterations) = parse_agent_run_caps(lookup)?;
        let (capability_parked_per_task, capability_parked_per_user, capability_parks_per_hour) = parse_capability_park_caps(lookup)?;
        let (agent_max_chain_depth, agent_max_run_depth) = parse_agent_depths(lookup)?;
        let agent_run_api = parse_true_false("KUBECLAW_AGENT_RUN_API", lookup("KUBECLAW_AGENT_RUN_API").as_deref(), false)?;
        let (agent_run_api_max_per_principal, access_grant_max_ttl_secs) = parse_api_limits(lookup)?;
        let model_windows = parse_model_windows(lookup("KUBECLAW_MODEL_CONTEXT_WINDOWS").as_deref())?;
        let background = BackgroundConfig::from_lookup(|k| lookup(k))?;
        let listener_tls = ListenerTlsFiles::from_lookup(|k| var(k).ok())?;
        let channel_token_max_ttl_secs = parse_channel_token_max_ttl(
            lookup("KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS").as_deref(),
        )?;
        Ok(CoordinatorConfig {
            grpc_bind,
            database_url,
            blob_bind,
            admin_bind,
            gateway_bind,
            metrics_bind,
            gateway,
            job_runner,
            namespace,
            catalog_path,
            keyring_path,
            broker_anthropic_base_url,
            broker_proxy_url,
            egress_profiles_path,
            egress_profiles,
            restricted_dns_ip,
            workspace_init_image,
            turn_max,
            approval_timeout,
            agent_run_approval,
            approval_max_args_bytes,
            turn_tool_concurrency,
            tool_rationale,
            activity,
            activity_retention,
            roster_max_age,
            tool_output_max_bytes,
            tool_output_scan_budget,
            parked_approval_notices,
            self_erase,
            approval_notice_arguments,
            sandbox_exec,
            sandbox_warm,
            sandbox_warm_max_seconds,
            sandbox_warm_per_principal,
            sandbox_warm_task_max_seconds,
            sandbox_warm_task_per_principal,
            sandbox_warm_total,
            volumes,
            task_network_policies,
            task_network_policy_deny_cidrs,
            task_network_policy_allow_cidrs,
            volume_max_mib,
            volume_per_principal,
            volume_principal_max_mib,
            volume_total,
            approval_ui_url,
            agent_max_per_turn,
            db_max_connections,
            agent_max_deadline_seconds,
            agent_max_background,
            agent_max_per_task, capability_tool_timeout_max_seconds, agent_max_iterations, task_max_running_per_principal: parse_task_max_running_per_principal(lookup("KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL").as_deref())?,
            capability_parked_per_task,
            capability_parked_per_user,
            capability_parks_per_hour,
            agent_max_chain_depth,
            agent_max_run_depth,
            agent_run_api,
            agent_run_api_max_per_principal,
            access_grant_max_ttl_secs,
            model_windows,
            llm: crate::llm::routing_config::LlmRouting::from_lookup(lookup)?,
            oidc_issuer,
            oidc_clock_skew_secs,
            hook_notice_tick_secs,
            retention_audit_days,
            retention_outbox_days,
            retention_task_result_days,
            retention_agent_run_days,
            retention_turn_days,
            retention_usage_days,
            retention_usage_daily_days,
            retention_conversation_days,
            egress_tag_grace: parse_egress_tag_grace(lookup("KUBECLAW_EGRESS_TAG_GRACE_MS").as_deref())?,
            retention_egress_event_days: parse_retention_days("KUBECLAW_EGRESS_EVENT_RETENTION_DAYS", lookup("KUBECLAW_EGRESS_EVENT_RETENTION_DAYS").as_deref(), 30, 1, 3650)?,
            model_prices,
            turn_recovery_max_age_secs,
            turn_max_resumes,
            turn_resume_max_age_secs,
            singleton_lock: true,
            mode, leader_poll, recovery_tick, binary_version, signal_poll,
            retention_tick_secs,
            task_event_tick_secs,
            capability_probe_interval_secs,
            oidc_audience,
            broker_oidc_jwks_url,
            admin_oidc,
            broker_matrix_verify_url,
            broker_verify_base_url,
            background,
            listener_tls,
            channel_token_max_ttl_secs,
        })
    }
}

/// Issuer/audience/JWKS URL of the admin OIDC verifier (#12/#4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminOidcConfig {
    pub issuer: String,
    pub audience: String,
    pub jwks_url: String,
}

impl AdminOidcConfig {
    /// `KUBECLAW_ADMIN_OIDC_AUDIENCE` is what enables admin OIDC login; without
    /// it this is `Ok(None)` and the admin surface refuses `Credentials::Oidc`
    /// (there is no fallback to the channel verifier). Issuer and JWKS URL
    /// default to the install-wide values and the config is an error when
    /// neither is available. An audience equal to the install-wide channel
    /// audience is refused at startup: it would make a channel ID token a
    /// valid admin login, which is the bug this verifier exists to close.
    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
        oidc_issuer: Option<&str>,
        oidc_audience: Option<&str>,
        broker_jwks_url: Option<&str>,
    ) -> anyhow::Result<Option<Self>> {
        let Some(audience) = lookup("KUBECLAW_ADMIN_OIDC_AUDIENCE").filter(|a| !a.is_empty())
        else {
            return Ok(None);
        };
        if Some(audience.as_str()) == oidc_audience {
            anyhow::bail!(
                "KUBECLAW_ADMIN_OIDC_AUDIENCE must differ from KUBECLAW_OIDC_AUDIENCE: \
                 with the same audience an ID token issued for a channel would also be a valid admin login"
            );
        }
        let issuer = lookup("KUBECLAW_ADMIN_OIDC_ISSUER")
            .or_else(|| oidc_issuer.map(str::to_string))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "KUBECLAW_ADMIN_OIDC_AUDIENCE is set but neither KUBECLAW_ADMIN_OIDC_ISSUER nor KUBECLAW_OIDC_ISSUER is"
                )
            })?;
        let jwks_url = lookup("KUBECLAW_ADMIN_OIDC_JWKS_URL")
            .or_else(|| broker_jwks_url.map(str::to_string))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "KUBECLAW_ADMIN_OIDC_AUDIENCE is set but neither KUBECLAW_ADMIN_OIDC_JWKS_URL nor KUBECLAW_BROKER_OIDC_JWKS_URL is"
                )
            })?;
        Ok(Some(Self {
            issuer,
            audience,
            jwks_url,
        }))
    }

    /// `KUBECLAW_ADMIN_OIDC_ISSUER` / `KUBECLAW_ADMIN_OIDC_JWKS_URL` set while `KUBECLAW_ADMIN_OIDC_AUDIENCE` is not:
    /// admin OIDC login stays disabled, which an operator who set the other two would not expect. `Some(message)`
    /// names the missing variable; startup logs it at warn.
    pub fn orphan_warning(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
        let set = |k: &str| lookup(k).is_some_and(|v| !v.is_empty());
        if set("KUBECLAW_ADMIN_OIDC_AUDIENCE") {
            return None;
        }
        let present: Vec<&str> = ["KUBECLAW_ADMIN_OIDC_ISSUER", "KUBECLAW_ADMIN_OIDC_JWKS_URL"]
            .into_iter()
            .filter(|k| set(k))
            .collect();
        if present.is_empty() {
            return None;
        }
        Some(format!(
            "{} set but KUBECLAW_ADMIN_OIDC_AUDIENCE is not: admin OIDC login stays disabled until KUBECLAW_ADMIN_OIDC_AUDIENCE is set",
            present.join(" and ")
        ))
    }
}

/// `KUBECLAW_FLOW_READER_SERVICE_ACCOUNT` (E3): the ServiceAccount of the Hubble flow reader, `<namespace>/<serviceaccount>` with
/// DNS-1123 parts. Unset or empty: `None`, and `POST /v1/egress-events` refuses `source: cni`. The value returned is the exact
/// TokenReview username (`system:serviceaccount:<ns>:<sa>`) the reader's token must resolve to. Invalid is a startup error.
pub fn parse_flow_reader_service_account(raw: Option<&str>) -> anyhow::Result<Option<String>> {
    const NAME: &str = "KUBECLAW_FLOW_READER_SERVICE_ACCOUNT";
    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    match raw.split_once('/') {
        Some((ns, sa))
            if kubeclaw_store::registry::valid_workload_namespace(ns)
                && kubeclaw_store::registry::valid_workload_service_account(sa) =>
        {
            Ok(Some(format!("system:serviceaccount:{ns}:{sa}")))
        }
        _ => anyhow::bail!("{NAME} must be <namespace>/<serviceaccount> (DNS-1123 names), got {raw:?}"),
    }
}

/// Default for `KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS` (24 h).
pub const DEFAULT_CHANNEL_TOKEN_MAX_TTL_SECS: u64 = 86_400;

/// Parses `KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS`: unset = 86400; otherwise digits only and at least 60
/// (a shorter ceiling could never be renewed in time). Invalid is a startup error.
pub fn parse_channel_token_max_ttl(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u64> {
    parse_bounded_seconds(
        "KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS",
        raw,
        DEFAULT_CHANNEL_TOKEN_MAX_TTL_SECS,
        60,
        u64::from(u32::MAX),
    )
}

pub const BACKGROUND_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// Added to the effective deadline for the broker token and the delegation `exp` (D9, D10).
pub const BACKGROUND_TOKEN_SLACK: std::time::Duration = std::time::Duration::from_secs(60);

/// Time bounds of the scheduler-tick work on Kubernetes (G5c final review, spec P10). Not environment variables: they
/// exist so a test can run a hung runner in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunnerBounds {
    /// One `observe_background` / `delete_background` call.
    pub call: std::time::Duration,
    /// One `collect_background` call (reads up to 8 MiB of log).
    pub collect: std::time::Duration,
    /// Reconcile and reap together may spend at most this long per tick; leftover rows wait for the next tick.
    pub tick_budget: std::time::Duration,
}

impl Default for RunnerBounds {
    fn default() -> Self {
        RunnerBounds {
            call: std::time::Duration::from_secs(10),
            collect: std::time::Duration::from_secs(30),
            tick_budget: std::time::Duration::from_secs(20),
        }
    }
}

/// Default for KUBECLAW_TOOL_SCRATCH_MAX_MIB: the largest tool scratch volume, in MiB.
pub const DEFAULT_TOOL_SCRATCH_MAX_MIB: u32 = 2048;
/// Default for KUBECLAW_TOOL_SHM_MAX_MIB: the largest tool `/dev/shm`, in MiB
/// (docs/specs/2026-10-27-v2-tool-pod-small.md M7).
pub const DEFAULT_TOOL_SHM_MAX_MIB: u32 = 1024;

/// Default for KUBECLAW_TASK_OUTPUT_MAX_BYTES (docs/specs/2026-10-30-v2-task-progress-and-output.md 4.4): the largest final
/// output one background tool Job may upload through the gateway, 32 MiB; accepted `1 MiB ..= 64 MiB` (the table CHECKs'
/// hard ceiling).
pub const DEFAULT_TASK_OUTPUT_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// G5c knobs (spec §16). `poll_interval` is not an environment variable: it exists so a test can run a supervisor at 10 ms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundConfig {
    pub max_jobs: i64,
    pub start_seconds: u64,
    pub max_deadline_seconds: u64,
    /// `KUBECLAW_TOOL_SCRATCH_MAX_MIB` (docs/specs/2026-10-25-v2-tool-scratch.md): operator ceiling on a tool Job's `/tmp`
    /// scratch size, `1..=65536` MiB. Applies to every tool Job, not only background ones; it lives here because the
    /// background settings are the one strict-digits range table.
    pub scratch_max_mib: u32,
    /// `KUBECLAW_TOOL_SHM_MAX_MIB` (docs/specs/2026-10-27-v2-tool-pod-small.md M7): operator ceiling on a tool Job's
    /// memory-backed `/dev/shm`, `1..=65536` MiB. Applies to every tool Job; it lives here beside `scratch_max_mib`
    /// because the background settings are the one strict-digits range table.
    pub shm_max_mib: u32,
    /// `KUBECLAW_TASK_OUTPUT_MAX_BYTES`: the cap on the final output one background Job uploads through the gateway,
    /// `1 MiB ..= 64 MiB`. It lives here beside `scratch_max_mib` because the background settings are the one
    /// strict-digits range table; the gateway reads it through `GatewayState`.
    pub task_output_max_bytes: u64,
    pub poll_interval: std::time::Duration,
    /// `KUBECLAW_AGENT_RUN_LEASE_SECONDS` (docs/specs/2026-11-23-v2-agent-run-leases.md L7): how long a running subagent run stays
    /// owned without a heartbeat, `15..=600` s, default 60. The heartbeat runs every third of it; a background run stops itself a sixth
    /// before it lapses. Tests set a shorter value on this field, never through the environment.
    pub agent_run_lease: std::time::Duration,
    /// `KUBECLAW_AGENT_RUN_MAX_RESUMES` (docs/specs/2026-11-24-v2-agent-run-transcripts.md T6): how many times a recovered background
    /// run is requeued before it is failed, `0..=3`, default 2 (0 restores the cycle 5 behaviour). Tests set it on this field.
    pub agent_run_max_resumes: i32,
    pub bounds: RunnerBounds,
}

impl Default for BackgroundConfig {
    fn default() -> Self {
        BackgroundConfig {
            max_jobs: 32,
            start_seconds: 300,
            max_deadline_seconds: 86_400,
            scratch_max_mib: DEFAULT_TOOL_SCRATCH_MAX_MIB,
            shm_max_mib: DEFAULT_TOOL_SHM_MAX_MIB,
            task_output_max_bytes: DEFAULT_TASK_OUTPUT_MAX_BYTES,
            poll_interval: BACKGROUND_POLL_INTERVAL,
            agent_run_lease: DEFAULT_AGENT_RUN_LEASE,
            agent_run_max_resumes: DEFAULT_AGENT_RUN_MAX_RESUMES,
            bounds: RunnerBounds::default(),
        }
    }
}

/// The default of `KUBECLAW_SANDBOX_WARM_MAX_SECONDS`.
pub const DEFAULT_SANDBOX_WARM_MAX_SECONDS: u64 = 3600;

/// The default of `KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS`.
pub const DEFAULT_SANDBOX_WARM_TASK_MAX_SECONDS: u64 = 86_400;

/// The default of `KUBECLAW_VOLUME_MAX_MIB`.
pub const DEFAULT_VOLUME_MAX_MIB: u64 = 10_240;

/// The default of `KUBECLAW_AGENT_RUN_LEASE_SECONDS`.
pub const DEFAULT_AGENT_RUN_LEASE: std::time::Duration = std::time::Duration::from_secs(60);

/// The default of `KUBECLAW_AGENT_RUN_MAX_RESUMES`.
pub const DEFAULT_AGENT_RUN_MAX_RESUMES: i32 = 2;

impl BackgroundConfig {
    pub fn from_lookup(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> anyhow::Result<Self> {
        let d = BackgroundConfig::default();
        let read = |var: &'static str, default: u64, min: u64, max: u64| {
            parse_bounded_seconds(var, get(var).as_deref(), default, min, max)
        };
        Ok(BackgroundConfig {
            max_jobs: read("KUBECLAW_BACKGROUND_JOBS_MAX", d.max_jobs as u64, 1, 1000)? as i64,
            start_seconds: read(
                "KUBECLAW_BACKGROUND_JOB_START_SECONDS",
                d.start_seconds,
                10,
                3600,
            )?,
            max_deadline_seconds: read(
                "KUBECLAW_BACKGROUND_JOB_MAX_SECONDS",
                d.max_deadline_seconds,
                1,
                604_800,
            )?,
            scratch_max_mib: read(
                "KUBECLAW_TOOL_SCRATCH_MAX_MIB",
                u64::from(d.scratch_max_mib),
                1,
                65_536,
            )? as u32,
            shm_max_mib: read(
                "KUBECLAW_TOOL_SHM_MAX_MIB",
                u64::from(d.shm_max_mib),
                1,
                65_536,
            )? as u32,
            task_output_max_bytes: read(
                "KUBECLAW_TASK_OUTPUT_MAX_BYTES",
                d.task_output_max_bytes,
                1_048_576,
                67_108_864,
            )?,
            poll_interval: d.poll_interval,
            agent_run_lease: std::time::Duration::from_secs(read(
                "KUBECLAW_AGENT_RUN_LEASE_SECONDS",
                d.agent_run_lease.as_secs(),
                15,
                600,
            )?),
            agent_run_max_resumes: read("KUBECLAW_AGENT_RUN_MAX_RESUMES", d.agent_run_max_resumes as u64, 0, 3)? as i32,
            bounds: d.bounds,
        })
    }

    /// `min(manifest background.deadline_seconds, operator ceiling)` (D2). The manifest is stored as submitted, so
    /// raising the ceiling later takes effect without re-registering.
    pub fn effective_deadline(&self, manifest_seconds: u32) -> u64 {
        u64::from(manifest_seconds).min(self.max_deadline_seconds)
    }
}

/// Whether this process runs alone (`single`, the default) or beside peer replicas (`active`, HA-D27). `as_str` is also the value
/// stored in `coordinator_instance.mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinatorMode {
    Single,
    Active,
}

impl CoordinatorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            CoordinatorMode::Single => "single",
            CoordinatorMode::Active => "active",
        }
    }
}

/// `KUBECLAW_COORDINATOR_MODE`: unset or empty = `single`; exactly `single` or `active` (case-sensitive).
pub fn parse_mode(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<CoordinatorMode> {
    let Some(raw) = raw else { return Ok(CoordinatorMode::Single) };
    match raw.to_str() {
        Some("") | Some("single") => Ok(CoordinatorMode::Single),
        Some("active") => Ok(CoordinatorMode::Active),
        _ => Err(anyhow::anyhow!("KUBECLAW_COORDINATOR_MODE must be `single` or `active`, got {raw:?}")),
    }
}

/// The active-mode drain window when `KUBECLAW_COORDINATOR_DRAIN_SECONDS` is unset.
pub const DEFAULT_DRAIN_SECONDS: u64 = 120;

/// `KUBECLAW_COORDINATOR_DRAIN_SECONDS`: how long an active replica drains after a stop signal, `0..=600`, default 120.
/// Single mode has no drain: a valid value is ignored (one INFO line) and the result is 0; an unparsable or out-of-range value
/// fails startup in both modes.
pub fn parse_drain(raw: Option<&std::ffi::OsStr>, mode: CoordinatorMode) -> anyhow::Result<std::time::Duration> {
    let seconds = parse_bounded_seconds("KUBECLAW_COORDINATOR_DRAIN_SECONDS", raw, DEFAULT_DRAIN_SECONDS, 0, 600)?;
    if mode == CoordinatorMode::Single {
        if raw.is_some() {
            tracing::info!("KUBECLAW_COORDINATOR_DRAIN_SECONDS is ignored in single mode");
        }
        return Ok(std::time::Duration::ZERO);
    }
    Ok(std::time::Duration::from_secs(seconds))
}

/// `KUBECLAW_COORDINATOR_SIGNAL_POLL_MS` (hidden test hook): default 2000, `500..=10000`.
pub fn parse_signal_poll(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<std::time::Duration> {
    parse_bounded_seconds("KUBECLAW_COORDINATOR_SIGNAL_POLL_MS", raw, 2000, 500, 10000).map(std::time::Duration::from_millis)
}

/// `KUBECLAW_COORDINATOR_PEER_CONNECT_MS` (hidden): the connect timeout of a call forwarded to a peer replica, default 2000, `500..=10000`.
pub fn parse_peer_connect(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<std::time::Duration> {
    parse_bounded_seconds("KUBECLAW_COORDINATOR_PEER_CONNECT_MS", raw, 2000, 500, 10000).map(std::time::Duration::from_millis)
}

/// `KUBECLAW_COORDINATOR_LEADER_POLL_MS`: default 2000, `500..=10000`.
pub fn parse_leader_poll(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<std::time::Duration> {
    parse_bounded_seconds("KUBECLAW_COORDINATOR_LEADER_POLL_MS", raw, 2000, 500, 10000).map(std::time::Duration::from_millis)
}

/// Hidden switch for the two test hooks below: honoured only when exactly `1`. Never documented for operators.
pub const TEST_HOOKS_VAR: &str = "KUBECLAW_UNSTABLE_TEST_HOOKS";
/// Hidden override of the recovery loop's tick (HA R3), honoured only with [`TEST_HOOKS_VAR`]=1.
pub const RECOVERY_TICK_VAR: &str = "KUBECLAW_UNSTABLE_RECOVERY_TICK_MS";
/// Hidden override of the binary version written to the replica row (HA R3), honoured only with [`TEST_HOOKS_VAR`]=1.
pub const BINARY_VERSION_VAR: &str = "KUBECLAW_UNSTABLE_BINARY_VERSION";

/// The recovery tick: `raw` (milliseconds, `100..=60000`) or the mode's default, 30 s in single mode and 5 s in active mode.
pub fn parse_recovery_tick(raw: Option<&std::ffi::OsStr>, mode: CoordinatorMode) -> anyhow::Result<std::time::Duration> {
    let default = match mode {
        CoordinatorMode::Single => crate::turn::recovery::FULL_PASS_EVERY,
        CoordinatorMode::Active => crate::turn::recovery::RECOVERY_TICK_ACTIVE,
    };
    let default_ms = u64::try_from(default.as_millis()).unwrap_or(u64::MAX);
    parse_bounded_seconds(RECOVERY_TICK_VAR, raw, default_ms, 100, 60000).map(std::time::Duration::from_millis)
}

/// The replica-identity settings (mode, test hooks, leader poll), read together so `CoordinatorConfig::from_lookup` stays short. Active mode's
/// listener-TLS refusal runs here, right after the mode is known.
pub struct ReplicaSettings;

impl ReplicaSettings {
    pub fn from_lookup(
        lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    ) -> anyhow::Result<(CoordinatorMode, std::time::Duration, std::time::Duration, Option<String>, std::time::Duration)> {
        let test_hooks = lookup(TEST_HOOKS_VAR).is_some_and(|v| v == "1");
        if test_hooks {
            tracing::warn!("{TEST_HOOKS_VAR}=1: test hooks are enabled; never set this in production");
        }
        let mode = parse_mode(lookup("KUBECLAW_COORDINATOR_MODE").as_deref())?;
        // Before `ListenerTlsFiles::from_lookup` checks the pair and the files are loaded: active mode refuses either variable (exit 70).
        crate::replica::refuse_listener_tls(mode, |k| lookup(k).and_then(|v| v.into_string().ok()))?;
        let leader_poll = parse_leader_poll(lookup("KUBECLAW_COORDINATOR_LEADER_POLL_MS").as_deref())?;
        let tick_override = lookup(RECOVERY_TICK_VAR).filter(|_| test_hooks);
        let recovery_tick = parse_recovery_tick(tick_override.as_deref(), mode)?;
        let binary_version = lookup(BINARY_VERSION_VAR)
            .filter(|_| test_hooks)
            .and_then(|v| v.into_string().ok())
            .filter(|v| !v.is_empty());
        let signal_poll = parse_signal_poll(lookup("KUBECLAW_COORDINATOR_SIGNAL_POLL_MS").as_deref())?;
        Ok((mode, leader_poll, recovery_tick, binary_version, signal_poll))
    }
}

/// The four listener binds and the database URL, parsed from `var`.
fn parse_binds(
    var: &dyn Fn(&str) -> Result<String, ()>,
) -> anyhow::Result<(SocketAddr, SocketAddr, SocketAddr, SocketAddr, String)> {
    let bind = |name: &str, default: &str| -> anyhow::Result<SocketAddr> {
        var(name)
            .unwrap_or_else(|_| default.to_string())
            .parse()
            .map_err(|e| anyhow::anyhow!("{name} must be a socket address: {e}"))
    };
    let grpc_bind = bind("KUBECLAW_GRPC_BIND", "0.0.0.0:9000")?;
    let database_url = var("KUBECLAW_DATABASE_URL").map_err(|_| anyhow::anyhow!("KUBECLAW_DATABASE_URL must be set"))?;
    let blob_bind = bind("KUBECLAW_BLOB_BIND", "0.0.0.0:9001")?;
    let admin_bind = bind("KUBECLAW_ADMIN_BIND", "0.0.0.0:9002")?;
    let gateway_bind = bind("KUBECLAW_GATEWAY_BIND", "0.0.0.0:9003")?;
    Ok((grpc_bind, blob_bind, admin_bind, gateway_bind, database_url))
}

/// The strict digits-only parser of `parse_turn_max`, generalised: unset = `default`; otherwise ASCII digits only
/// (no sign, no whitespace, no non-UTF-8) within `min..=max`; anything else is a startup error naming `var`.
pub fn parse_bounded_seconds(
    var: &str,
    raw: Option<&std::ffi::OsStr>,
    default: u64,
    min: u64,
    max: u64,
) -> anyhow::Result<u64> {
    let Some(raw) = raw else { return Ok(default) };
    let bad = || anyhow::anyhow!("{var} must be an integer between {min} and {max}, got {raw:?}");
    let s = raw.to_str().ok_or_else(bad)?;
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let n: u64 = s.parse().map_err(|_| bad())?;
    if !(min..=max).contains(&n) {
        return Err(bad());
    }
    Ok(n)
}

/// Parses one `KUBECLAW_RETENTION_*_DAYS` variable: unset or empty = `default`; `0` = keep forever; otherwise ASCII digits within
/// `min..=max`. Anything else is a startup error naming the variable.
pub fn parse_retention_days(var: &str, raw: Option<&std::ffi::OsStr>, default: u32, min: u32, max: u32) -> anyhow::Result<u32> {
    let Some(raw) = raw else { return Ok(default) };
    let bad = || anyhow::anyhow!("{var} must be 0 (keep forever) or an integer between {min} and {max}, got {raw:?}");
    let s = raw.to_str().ok_or_else(bad)?;
    if s.is_empty() {
        return Ok(default);
    }
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let n: u32 = s.parse().map_err(|_| bad())?;
    if n != 0 && !(min..=max).contains(&n) {
        return Err(bad());
    }
    Ok(n)
}

/// Minimum `KUBECLAW_RETENTION_USAGE_DAILY_DAYS`: the longest month, so a month's budget is never cut.
pub const MIN_RETENTION_USAGE_DAILY_DAYS: u32 = 32;

/// Parses `KUBECLAW_RETENTION_USAGE_DAILY_DAYS`: unset or empty = 400; `0` keeps forever; else digits in `32..=3650`. A value in `1..=31` is
/// a startup error naming the floor.
pub fn parse_retention_usage_daily_days(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u32> {
    const VAR: &str = "KUBECLAW_RETENTION_USAGE_DAILY_DAYS";
    if let Some(s) = raw.and_then(|r| r.to_str()) {
        if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n @ 1..=31) = s.parse::<u32>() {
                anyhow::bail!("{VAR} must be at least {MIN_RETENTION_USAGE_DAILY_DAYS} (the longest month); got {n}");
            }
        }
    }
    parse_retention_days(VAR, raw, 400, MIN_RETENTION_USAGE_DAILY_DAYS, 3650)
}

/// Parses `KUBECLAW_MODEL_PRICES` (docs/specs/2026-12-01-v2-usage-budgets.md 5.1): unset or empty = no prices; anything malformed is a
/// startup error naming the entry.
pub fn parse_model_prices(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<crate::usage::ModelPrices> {
    let Some(raw) = raw else { return Ok(Default::default()) };
    let s = raw.to_str().ok_or_else(|| anyhow::anyhow!("KUBECLAW_MODEL_PRICES is not valid UTF-8"))?;
    crate::usage::ModelPrices::parse(s).map_err(|e| anyhow::anyhow!(e))
}

/// Parses `KUBECLAW_RETENTION_TICK_SECS`: unset or empty = `None`; otherwise whole seconds in `1..=3600`.
pub fn parse_retention_tick(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<Option<u64>> {
    match raw {
        None => Ok(None),
        Some(r) if r.is_empty() => Ok(None),
        Some(r) => parse_bounded_seconds("KUBECLAW_RETENTION_TICK_SECS", Some(r), 0, 1, 3600).map(Some),
    }
}

/// Default for KUBECLAW_OIDC_CLOCK_SKEW_SECS: the leeway applied to an OIDC ID token's `exp`.
pub const DEFAULT_OIDC_CLOCK_SKEW_SECS: u64 = 60;

/// Parses `KUBECLAW_OIDC_CLOCK_SKEW_SECS`: unset = 60; otherwise ASCII digits only within `0..=300`. Anything else is a startup
/// error naming the variable (fail closed, never a default).
pub fn parse_oidc_clock_skew(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u64> {
    parse_bounded_seconds("KUBECLAW_OIDC_CLOCK_SKEW_SECS", raw, DEFAULT_OIDC_CLOCK_SKEW_SECS, 0, 300)
}

/// Default for KUBECLAW_HOOK_NOTICE_TICK_SECS: the hook-notice worker's tick, `crate::hook_notice::TICK`.
pub const DEFAULT_HOOK_NOTICE_TICK_SECS: u64 = 10;

/// Parses `KUBECLAW_HOOK_NOTICE_TICK_SECS` (test-only): unset = 10; otherwise ASCII digits only within `1..=60`. Anything else is a
/// startup error naming the variable (fail closed, never a default).
pub fn parse_hook_notice_tick(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u64> {
    parse_bounded_seconds("KUBECLAW_HOOK_NOTICE_TICK_SECS", raw, DEFAULT_HOOK_NOTICE_TICK_SECS, 1, 60)
}

/// Default for KUBECLAW_TASK_EVENT_TICK_SECS: the task-event worker's tick, `crate::task::events::TASK_EVENT_TICK`.
pub const DEFAULT_TASK_EVENT_TICK_SECS: u64 = 5;

/// Parses `KUBECLAW_TASK_EVENT_TICK_SECS` (test-only): unset = 5; otherwise ASCII digits only within `1..=60`. Anything else is a
/// startup error naming the variable (fail closed, never a default).
pub fn parse_task_event_tick(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u64> {
    parse_bounded_seconds("KUBECLAW_TASK_EVENT_TICK_SECS", raw, DEFAULT_TASK_EVENT_TICK_SECS, 1, 60)
}

/// Default for KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS: the prober's base interval, `ProbeConfig::default().interval`.
pub const DEFAULT_CAPABILITY_PROBE_INTERVAL_SECS: u64 = 30;

/// Parses `KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS` (test-only): unset = 30; otherwise ASCII digits only within `1..=300`. Anything
/// else is a startup error naming the variable (fail closed, never a default).
pub fn parse_capability_probe_interval(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u64> {
    parse_bounded_seconds("KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS", raw, DEFAULT_CAPABILITY_PROBE_INTERVAL_SECS, 1, 300)
}

/// Parses `KUBECLAW_AGENT_RUN_APPROVAL_SECONDS`: unset = 3600 s; otherwise ASCII digits only within `60..=86400`.
pub fn parse_agent_run_approval(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<std::time::Duration> {
    parse_bounded_seconds("KUBECLAW_AGENT_RUN_APPROVAL_SECONDS", raw, crate::turn::control::DEFAULT_AGENT_RUN_APPROVAL_SECONDS, 60, 86_400)
        .map(std::time::Duration::from_secs)
}

/// Parses `KUBECLAW_APPROVAL_TIMEOUT_SECONDS`: unset = 120 s; otherwise ASCII digits only within `10..=3600`.
pub fn parse_approval_timeout(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<std::time::Duration> {
    parse_bounded_seconds("KUBECLAW_APPROVAL_TIMEOUT_SECONDS", raw, 120, 10, 3600).map(std::time::Duration::from_secs)
}

/// Parses `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` (docs/specs/2026-11-09-v2-approval-args-ceiling.md section 3): unset = 4000;
/// otherwise ASCII digits only within `1000..=32768`. Anything else is a startup error naming the variable.
pub fn parse_approval_max_args_bytes(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<usize> {
    use crate::turn::approval::{DEFAULT_APPROVAL_MAX_ARGS_BYTES as D, MAX_APPROVAL_MAX_ARGS_BYTES as MAX, MIN_APPROVAL_MAX_ARGS_BYTES as MIN};
    parse_bounded_seconds("KUBECLAW_APPROVAL_MAX_ARGS_BYTES", raw, D as u64, MIN as u64, MAX as u64).map(|n| n as usize)
}

/// Default for `KUBECLAW_TURN_TOOL_CONCURRENCY`: up to this many opted-in tool calls of one turn run at once.
pub const DEFAULT_TURN_TOOL_CONCURRENCY: usize = 4;

/// Parses `KUBECLAW_TURN_TOOL_CONCURRENCY`: unset = 4; otherwise ASCII digits only (no sign, no whitespace, no non-UTF-8) within
/// `1..=8`. Anything else is a startup error naming the variable (fail closed, never a default). `parse_bounded_seconds` is the
/// repo's strict digits-only parser; it is reused here for a count (as `parse_oidc_clock_skew` already does for a leeway).
pub fn parse_turn_tool_concurrency(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<usize> {
    let n = parse_bounded_seconds(
        "KUBECLAW_TURN_TOOL_CONCURRENCY",
        raw,
        DEFAULT_TURN_TOOL_CONCURRENCY as u64,
        1,
        crate::turn::control::MAX_TURN_TOOL_CONCURRENCY as u64,
    )?;
    Ok(usize::try_from(n)?)
}

/// Default for `KUBECLAW_DB_MAX_CONNECTIONS`.
pub const DEFAULT_DB_MAX_CONNECTIONS: u32 = 10;

/// Parses `KUBECLAW_DB_MAX_CONNECTIONS`: unset or empty = 10; otherwise ASCII digits only within `2..=100`; anything else is a
/// startup error naming the variable.
pub fn parse_db_max_connections(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u32> {
    let raw = raw.filter(|r| !r.is_empty());
    let n = parse_bounded_seconds("KUBECLAW_DB_MAX_CONNECTIONS", raw, DEFAULT_DB_MAX_CONNECTIONS as u64, 2, 100)?;
    Ok(u32::try_from(n)?)
}

/// Parses `KUBECLAW_AGENT_MAX_PER_TURN`: unset = 8; otherwise ASCII digits only within `1..=32`; anything else is a startup error.
pub fn parse_agent_max_per_turn(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u32> {
    let n = parse_bounded_seconds(
        "KUBECLAW_AGENT_MAX_PER_TURN",
        raw,
        crate::turn::control::DEFAULT_AGENT_MAX_PER_TURN as u64,
        1,
        32,
    )?;
    Ok(u32::try_from(n)?)
}

/// Parses `KUBECLAW_AGENT_MAX_DEADLINE_SECONDS`: unset = 3600; otherwise ASCII digits only within `30..=86400`.
pub fn parse_agent_max_deadline_seconds(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u64> {
    parse_bounded_seconds(
        "KUBECLAW_AGENT_MAX_DEADLINE_SECONDS",
        raw,
        crate::turn::control::DEFAULT_AGENT_MAX_DEADLINE_SECONDS,
        30,
        86_400,
    )
}

/// Parses `KUBECLAW_AGENT_MAX_BACKGROUND`: unset = 50; otherwise ASCII digits only within `1..=1000`.
pub fn parse_agent_max_background(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u32> {
    let n = parse_bounded_seconds(
        "KUBECLAW_AGENT_MAX_BACKGROUND",
        raw,
        crate::turn::control::DEFAULT_AGENT_MAX_BACKGROUND as u64,
        1,
        1000,
    )?;
    Ok(u32::try_from(n)?)
}

/// Parses `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL`: unset = 20; otherwise ASCII digits only within `1..=500`.
pub fn parse_task_max_running_per_principal(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u32> {
    let n = parse_bounded_seconds(
        "KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL",
        raw,
        u64::from(crate::turn::control::DEFAULT_TASK_MAX_RUNNING_PER_PRINCIPAL),
        1,
        500,
    )?;
    Ok(u32::try_from(n)?)
}

/// Parses `KUBECLAW_AGENT_MAX_PER_TASK`: unset = 4; otherwise ASCII digits only within `1..=20`.
pub fn parse_agent_max_per_task(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u32> {
    let n = parse_bounded_seconds(
        "KUBECLAW_AGENT_MAX_PER_TASK",
        raw,
        crate::turn::control::DEFAULT_AGENT_MAX_PER_TASK as u64,
        1,
        20,
    )?;
    Ok(u32::try_from(n)?)
}

/// Parses `KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`: unset = 120; otherwise ASCII digits only within `120..=3600`.
pub fn parse_capability_tool_timeout_max(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u64> {
    parse_bounded_seconds(
        "KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS",
        raw,
        crate::turn::control::DEFAULT_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS,
        120,
        3600,
    )
}

/// Parses `KUBECLAW_AGENT_MAX_ITERATIONS`: unset = 25; otherwise ASCII digits only within `1..=100`.
pub fn parse_agent_max_iterations(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u32> {
    let n = parse_bounded_seconds(
        "KUBECLAW_AGENT_MAX_ITERATIONS",
        raw,
        crate::turn::control::DEFAULT_AGENT_MAX_ITERATIONS as u64,
        1,
        u64::from(crate::turn::control::MAX_AGENT_MAX_ITERATIONS),
    )?;
    Ok(u32::try_from(n)?)
}

/// Parses `KUBECLAW_AGENT_MAX_CHAIN_DEPTH`: unset = 3; otherwise ASCII digits only within `0..=10`.
pub fn parse_agent_max_chain_depth(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u32> {
    let n = parse_bounded_seconds(
        "KUBECLAW_AGENT_MAX_CHAIN_DEPTH",
        raw,
        crate::turn::control::DEFAULT_AGENT_MAX_CHAIN_DEPTH as u64,
        0,
        crate::turn::control::MAX_AGENT_CHAIN_DEPTH as u64,
    )?;
    Ok(u32::try_from(n)?)
}

/// Parses `KUBECLAW_AGENT_MAX_RUN_DEPTH`: unset = 1; otherwise ASCII digits only within `0..=1`.
pub fn parse_agent_max_run_depth(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u32> {
    let n = parse_bounded_seconds(
        "KUBECLAW_AGENT_MAX_RUN_DEPTH",
        raw,
        crate::turn::control::DEFAULT_AGENT_MAX_RUN_DEPTH as u64,
        0,
        crate::turn::control::MAX_AGENT_RUN_DEPTH as u64,
    )?;
    Ok(u32::try_from(n)?)
}

/// Parses `KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL`: unset = 5; otherwise ASCII digits only within `1..=20`.
pub fn parse_agent_run_api_max_per_principal(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u32> {
    let n = parse_bounded_seconds(
        "KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL",
        raw,
        crate::turn::control::DEFAULT_AGENT_RUN_API_MAX_PER_PRINCIPAL as u64,
        1,
        crate::turn::control::MAX_AGENT_RUN_API_MAX_PER_PRINCIPAL as u64,
    )?;
    Ok(u32::try_from(n)?)
}

/// The caps on runs: `(KUBECLAW_AGENT_MAX_BACKGROUND, KUBECLAW_AGENT_MAX_PER_TASK, KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS,
/// KUBECLAW_AGENT_MAX_ITERATIONS)`.
fn parse_agent_run_caps(lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> anyhow::Result<(u32, u32, u64, u32)> {
    Ok((
        parse_agent_max_background(lookup("KUBECLAW_AGENT_MAX_BACKGROUND").as_deref())?,
        parse_agent_max_per_task(lookup("KUBECLAW_AGENT_MAX_PER_TASK").as_deref())?,
        parse_capability_tool_timeout_max(lookup("KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS").as_deref())?,
        parse_agent_max_iterations(lookup("KUBECLAW_AGENT_MAX_ITERATIONS").as_deref())?,
    ))
}

/// The warm sandbox pod caps: `(KUBECLAW_SANDBOX_WARM_PER_PRINCIPAL, KUBECLAW_SANDBOX_WARM_TOTAL, KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS,
/// KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL)`.
fn parse_warm_pod_caps(lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> anyhow::Result<(u32, u32, u64, u32)> {
    let get = |k: &str, default: u64, lo: u64, hi: u64| parse_bounded_seconds(k, lookup(k).as_deref(), default, lo, hi);
    Ok((
        get("KUBECLAW_SANDBOX_WARM_PER_PRINCIPAL", 2, 1, 10)? as u32,
        get("KUBECLAW_SANDBOX_WARM_TOTAL", 50, 1, 500)? as u32,
        get("KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS", DEFAULT_SANDBOX_WARM_TASK_MAX_SECONDS, 300, 86_400)?,
        get("KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL", 4, 1, 20)? as u32,
    ))
}

/// The managed-volume limits: `(KUBECLAW_VOLUME_MAX_MIB, KUBECLAW_VOLUME_PER_PRINCIPAL, KUBECLAW_VOLUME_PRINCIPAL_MAX_MIB, KUBECLAW_VOLUME_TOTAL)`.
fn parse_volume_limits(lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> anyhow::Result<(u64, u32, u64, u32)> {
    let get = |k: &str, default: u64, lo: u64, hi: u64| parse_bounded_seconds(k, lookup(k).as_deref(), default, lo, hi);
    Ok((
        get("KUBECLAW_VOLUME_MAX_MIB", DEFAULT_VOLUME_MAX_MIB, 64, 1_048_576)?,
        get("KUBECLAW_VOLUME_PER_PRINCIPAL", 10, 1, 100)? as u32,
        get("KUBECLAW_VOLUME_PRINCIPAL_MAX_MIB", 20_480, 64, 1_048_576)?,
        get("KUBECLAW_VOLUME_TOTAL", 500, 1, 10_000)? as u32,
    ))
}

/// Parses `KUBECLAW_CAPABILITY_PARKED_PER_TASK`: unset = 1; otherwise ASCII digits only within `1..=4`.
pub fn parse_capability_parked_per_task(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u32> {
    let default = crate::turn::control::DEFAULT_CAPABILITY_PARKED_PER_TASK as u64;
    Ok(u32::try_from(parse_bounded_seconds("KUBECLAW_CAPABILITY_PARKED_PER_TASK", raw, default, 1, 4)?)?)
}

/// Parses `KUBECLAW_CAPABILITY_PARKED_PER_USER`: unset = 3; otherwise ASCII digits only within `1..=20`.
pub fn parse_capability_parked_per_user(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u32> {
    let default = crate::turn::control::DEFAULT_CAPABILITY_PARKED_PER_USER as u64;
    Ok(u32::try_from(parse_bounded_seconds("KUBECLAW_CAPABILITY_PARKED_PER_USER", raw, default, 1, 20)?)?)
}

/// Parses `KUBECLAW_CAPABILITY_PARKS_PER_HOUR`: unset = 10; otherwise ASCII digits only within `1..=100`.
pub fn parse_capability_parks_per_hour(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<u32> {
    let default = crate::turn::control::DEFAULT_CAPABILITY_PARKS_PER_HOUR as u64;
    Ok(u32::try_from(parse_bounded_seconds("KUBECLAW_CAPABILITY_PARKS_PER_HOUR", raw, default, 1, 100)?)?)
}

/// The capability park limits: `(PARKED_PER_TASK, PARKED_PER_USER, PARKS_PER_HOUR)`.
fn parse_capability_park_caps(lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> anyhow::Result<(u32, u32, u32)> {
    Ok((
        parse_capability_parked_per_task(lookup("KUBECLAW_CAPABILITY_PARKED_PER_TASK").as_deref())?,
        parse_capability_parked_per_user(lookup("KUBECLAW_CAPABILITY_PARKED_PER_USER").as_deref())?,
        parse_capability_parks_per_hour(lookup("KUBECLAW_CAPABILITY_PARKS_PER_HOUR").as_deref())?,
    ))
}

/// The nesting limits: `(KUBECLAW_AGENT_MAX_CHAIN_DEPTH, KUBECLAW_AGENT_MAX_RUN_DEPTH)`.
fn parse_agent_depths(lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> anyhow::Result<(u32, u32)> {
    Ok((
        parse_agent_max_chain_depth(lookup("KUBECLAW_AGENT_MAX_CHAIN_DEPTH").as_deref())?,
        parse_agent_max_run_depth(lookup("KUBECLAW_AGENT_MAX_RUN_DEPTH").as_deref())?,
    ))
}

/// The per-user limits of the user-facing APIs: `(KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL, KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS)`.
fn parse_api_limits(lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> anyhow::Result<(u32, Option<u64>)> {
    Ok((
        parse_agent_run_api_max_per_principal(lookup("KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL").as_deref())?,
        parse_access_grant_max_ttl(lookup("KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS").as_deref())?,
    ))
}

/// Parses `KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS`: unset or empty = no maximum; otherwise ASCII digits within `60..=u32::MAX`.
pub fn parse_access_grant_max_ttl(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<Option<u64>> {
    const VAR: &str = "KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS";
    match raw {
        None => Ok(None),
        Some(r) if r.is_empty() => Ok(None),
        Some(r) => parse_bounded_seconds(VAR, Some(r), 0, 60, u64::from(u32::MAX)).map(Some),
    }
}

/// Parses `KUBECLAW_MODEL_CONTEXT_WINDOWS`: unset or EMPTY (deliberately, so an empty chart value means "none") = no entries; otherwise a comma list of `model=tokens`. A model name is
/// non-empty, has no whitespace or control character and no `=`; tokens are ASCII digits, at least `MIN_CONTEXT_WINDOW_TOKENS`, within
/// `u32`. An empty entry (`a=64000,`), a repeated model or anything else is a startup error naming the variable.
pub fn parse_model_windows(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<std::collections::HashMap<String, u32>> {
    const VAR: &str = "KUBECLAW_MODEL_CONTEXT_WINDOWS";
    let min = crate::turn::context::MIN_CONTEXT_WINDOW_TOKENS;
    let mut out = std::collections::HashMap::new();
    let Some(raw) = raw else { return Ok(out) };
    let s = raw.to_str().ok_or_else(|| anyhow::anyhow!("{VAR} must be UTF-8"))?;
    if s.is_empty() {
        return Ok(out);
    }
    for entry in s.split(',') {
        let bad = |why: &str| anyhow::anyhow!("{VAR}: entry {entry:?} {why} (expected model=tokens, tokens >= {min})");
        let (model, tokens) = entry.split_once('=').ok_or_else(|| bad("has no `=`"))?;
        if model.is_empty() || model.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(bad("has an empty or malformed model name"));
        }
        if tokens.is_empty() || !tokens.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad("has a window that is not a number"));
        }
        let window: u32 = tokens.parse().map_err(|_| bad("has a window that does not fit"))?;
        if window < min {
            return Err(bad("has a window below the minimum"));
        }
        if out.insert(model.to_string(), window).is_some() {
            return Err(bad("repeats a model"));
        }
    }
    Ok(out)
}

/// Startup check of `KUBECLAW_MODEL_CONTEXT_WINDOWS` against `KUBECLAW_MAX_OUTPUT_TOKENS` (D5): a run on a model whose window leaves no
/// room below the compaction threshold for one reply (`max_output_tokens >= threshold(window)`) could never make progress, so the entry is refused.
pub fn validate_model_windows(
    windows: &std::collections::HashMap<String, u32>,
    max_output_tokens: u32,
) -> anyhow::Result<()> {
    let mut names: Vec<&String> = windows.keys().collect();
    names.sort();
    for model in names {
        let window = windows[model];
        let threshold = crate::turn::context::threshold(window);
        if u64::from(max_output_tokens) >= threshold {
            anyhow::bail!(
                "KUBECLAW_MODEL_CONTEXT_WINDOWS: {model}={window} leaves no room for KUBECLAW_MAX_OUTPUT_TOKENS={max_output_tokens} (the compaction threshold is {threshold})"
            );
        }
    }
    Ok(())
}

/// Parses `KUBECLAW_TOOL_RATIONALE`: unset = on; otherwise exactly `on` or `off` (lowercase, no whitespace, UTF-8). Anything else is a
/// startup error naming the variable (fail closed, never a default).
pub fn parse_tool_rationale(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<bool> {
    match raw.map(|r| r.to_str()) {
        None => Ok(true),
        Some(Some("on")) => Ok(true),
        Some(Some("off")) => Ok(false),
        Some(_) => anyhow::bail!("KUBECLAW_TOOL_RATIONALE must be `on` or `off`"),
    }
}

/// Parses `KUBECLAW_ACTIVITY`: unset = on; otherwise exactly `on` or `off` (lowercase, no whitespace, UTF-8). Anything else is a startup
/// error naming the variable.
pub fn parse_activity(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<bool> {
    match raw.map(|r| r.to_str()) {
        None => Ok(true),
        Some(Some("on")) => Ok(true),
        Some(Some("off")) => Ok(false),
        Some(_) => anyhow::bail!("KUBECLAW_ACTIVITY must be `on` or `off`"),
    }
}

/// Parses `KUBECLAW_ACTIVITY_RETENTION_SECS`: unset = 900; otherwise whole seconds in `60..=3600`.
pub fn parse_activity_retention(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<std::time::Duration> {
    let Some(raw) = raw else { return Ok(crate::activity::DEFAULT_RETENTION) };
    let secs = raw
        .to_str()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| (60..=3600).contains(n))
        .ok_or_else(|| anyhow::anyhow!("KUBECLAW_ACTIVITY_RETENTION_SECS must be a whole number of seconds from 60 to 3600"))?;
    Ok(std::time::Duration::from_secs(secs))
}

/// Parses `KUBECLAW_ROSTER_MAX_AGE_SECS`: unset = 1800; otherwise whole seconds in `300..=86400`.
pub fn parse_roster_max_age(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<std::time::Duration> {
    let Some(raw) = raw else { return Ok(std::time::Duration::from_secs(1800)) };
    let secs = raw
        .to_str()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| (300..=86400).contains(n))
        .ok_or_else(|| anyhow::anyhow!("KUBECLAW_ROSTER_MAX_AGE_SECS must be a whole number of seconds from 300 to 86400"))?;
    Ok(std::time::Duration::from_secs(secs))
}

/// The default `KUBECLAW_TOOL_OUTPUT_MAX_BYTES`: 8 MiB, the same as the fixed background-Job log cap.
pub const DEFAULT_TOOL_OUTPUT_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Parses `KUBECLAW_TOOL_OUTPUT_MAX_BYTES`: unset = 8 MiB; otherwise whole bytes in `65536..=67108864`.
pub fn parse_tool_output_max_bytes(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<usize> {
    let Some(raw) = raw else { return Ok(DEFAULT_TOOL_OUTPUT_MAX_BYTES) };
    raw.to_str()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| (65536..=67_108_864).contains(n))
        .ok_or_else(|| anyhow::anyhow!("KUBECLAW_TOOL_OUTPUT_MAX_BYTES must be a whole number of bytes from 65536 to 67108864"))
}

/// The default `KUBECLAW_TOOL_OUTPUT_SCAN_BUDGET_MS`: 2 s.
pub const DEFAULT_TOOL_OUTPUT_SCAN_BUDGET: std::time::Duration = std::time::Duration::from_millis(2000);

/// Parses `KUBECLAW_TOOL_OUTPUT_SCAN_BUDGET_MS`: unset = 2000 ms; otherwise whole milliseconds in `100..=10000`.
pub fn parse_tool_output_scan_budget(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<std::time::Duration> {
    let Some(raw) = raw else { return Ok(DEFAULT_TOOL_OUTPUT_SCAN_BUDGET) };
    raw.to_str()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| (100..=10_000).contains(n))
        .map(std::time::Duration::from_millis)
        .ok_or_else(|| anyhow::anyhow!("KUBECLAW_TOOL_OUTPUT_SCAN_BUDGET_MS must be a whole number of milliseconds from 100 to 10000"))
}

/// Parses a boolean variable: unset = `default`; otherwise exactly `true` or `false` (lowercase, UTF-8). Anything else is a startup error
/// naming the variable.
pub fn parse_true_false(var: &str, raw: Option<&std::ffi::OsStr>, default: bool) -> anyhow::Result<bool> {
    match raw.map(|r| r.to_str()) {
        None => Ok(default),
        Some(Some("true")) => Ok(true),
        Some(Some("false")) => Ok(false),
        Some(_) => anyhow::bail!("{var} must be `true` or `false`"),
    }
}

/// The most entries `KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS` may hold (before the built-in ranges are added).
pub const MAX_TASK_NETWORK_POLICY_DENY_CIDRS: usize = 64;

/// The ranges a per-task NetworkPolicy never allows whatever the operator lists: link-local (cloud metadata), loopback, "this network" (`0.0.0.0/8`) and the IPv6 equivalents
/// (including the IPv6 cloud metadata address).
const BUILTIN_DENY_CIDRS: [&str; 6] = ["169.254.0.0/16", "127.0.0.0/8", "0.0.0.0/8", "::1/128", "fe80::/10", "fd00:ec2::254/128"];

/// The built-in always-denied ranges, sorted.
pub fn builtin_deny_cidrs() -> Vec<ipnet::IpNet> {
    merge_deny_cidrs(Vec::new())
}

/// `listed` plus the built-in ranges, sorted and deduplicated.
pub fn merge_deny_cidrs(listed: Vec<ipnet::IpNet>) -> Vec<ipnet::IpNet> {
    let mut all = listed;
    all.extend(BUILTIN_DENY_CIDRS.iter().map(|c| c.parse::<ipnet::IpNet>().expect("built-in deny range is valid")));
    all.sort();
    all.dedup();
    all
}

/// Parses a comma-separated CIDR list variable: unset or empty = no entries; otherwise at most 64 entries, each an IPv4 or IPv6 network address
/// (no host bits set; surrounding spaces are ignored). An empty entry (a stray comma), a malformed one, host bits or too many is a startup
/// error naming the variable.
pub fn parse_cidr_list(var: &str, raw: Option<&std::ffi::OsStr>) -> anyhow::Result<Vec<ipnet::IpNet>> {
    let Some(raw) = raw else { return Ok(Vec::new()) };
    let Some(raw) = raw.to_str() else { anyhow::bail!("{var} must be UTF-8") };
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (i, entry) in raw.split(',').enumerate() {
        let entry = entry.trim();
        if entry.is_empty() {
            anyhow::bail!("{var} entry {} is empty", i + 1);
        }
        let net: ipnet::IpNet = entry.parse().map_err(|_| anyhow::anyhow!("{var} entry {} is not a CIDR (for example 10.0.0.0/8)", i + 1))?;
        if net.addr() != net.network() {
            anyhow::bail!("{var} entry {} has host bits set; write the network address ({})", i + 1, net.trunc());
        }
        out.push(net);
    }
    if out.len() > MAX_TASK_NETWORK_POLICY_DENY_CIDRS {
        anyhow::bail!("{var} may list at most {MAX_TASK_NETWORK_POLICY_DENY_CIDRS} CIDRs");
    }
    Ok(out)
}

/// The six retention windows that share `parse_retention_days`, in the order audit, outbox, task result, agent run, turn, usage.
fn parse_retention_windows(lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> anyhow::Result<[u32; 6]> {
    let r_audit_days = parse_retention_days("KUBECLAW_RETENTION_AUDIT_DAYS", lookup("KUBECLAW_RETENTION_AUDIT_DAYS").as_deref(), 0, 7, 3650)?;
    let r_outbox_days = parse_retention_days("KUBECLAW_RETENTION_OUTBOX_DAYS", lookup("KUBECLAW_RETENTION_OUTBOX_DAYS").as_deref(), 30, 1, 3650)?;
    let r_task_result_days = parse_retention_days("KUBECLAW_RETENTION_TASK_RESULT_DAYS", lookup("KUBECLAW_RETENTION_TASK_RESULT_DAYS").as_deref(), 0, 1, 3650)?;
    let r_agent_run_days = parse_retention_days("KUBECLAW_RETENTION_AGENT_RUN_DAYS", lookup("KUBECLAW_RETENTION_AGENT_RUN_DAYS").as_deref(), 0, 1, 3650)?;
    let r_turn_days = parse_retention_days("KUBECLAW_RETENTION_TURN_DAYS", lookup("KUBECLAW_RETENTION_TURN_DAYS").as_deref(), 30, 1, 3650)?;
    let r_usage_days = parse_retention_days("KUBECLAW_RETENTION_USAGE_DAYS", lookup("KUBECLAW_RETENTION_USAGE_DAYS").as_deref(), 90, 1, 3650)?;
    Ok([r_audit_days, r_outbox_days, r_task_result_days, r_agent_run_days, r_turn_days, r_usage_days])
}

/// `KUBECLAW_TASK_NETWORK_POLICIES`, `KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS` and `KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS`: the gate, the deny
/// list with the built-in ranges merged in, and the allow list (sorted, deduplicated, no built-in ranges). The lists are parsed with the gate off
/// too (a malformed value is always an error); the gate on with no listed deny range is a startup error, while an empty allow list is not
/// (see `allow_list_warning`).
fn parse_task_network_policy(
    lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> anyhow::Result<(bool, Vec<ipnet::IpNet>, Vec<ipnet::IpNet>)> {
    const DENY: &str = "KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS";
    const ALLOW: &str = "KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS";
    let gate = parse_true_false("KUBECLAW_TASK_NETWORK_POLICIES", lookup("KUBECLAW_TASK_NETWORK_POLICIES").as_deref(), false)?;
    let listed = parse_cidr_list(DENY, lookup(DENY).as_deref())?;
    if gate && listed.is_empty() {
        anyhow::bail!("KUBECLAW_TASK_NETWORK_POLICIES=true needs {DENY}");
    }
    let mut allow = parse_cidr_list(ALLOW, lookup(ALLOW).as_deref())?;
    allow.sort();
    allow.dedup();
    Ok((gate, merge_deny_cidrs(listed), allow))
}

/// The text of the startup warning for the gate on with an empty allow list.
pub const ALLOW_LIST_EMPTY_WARNING: &str =
    "KUBECLAW_TASK_NETWORK_POLICIES is on and KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS is empty: every cidr target of a task scope is refused until you list the ranges a scope may name";

/// The startup warning of the gate on with an empty allow list (every `cidr` target is then refused), `None` otherwise. Not an error.
pub fn allow_list_warning(gate: bool, allow: &[ipnet::IpNet]) -> Option<&'static str> {
    (gate && allow.is_empty()).then_some(ALLOW_LIST_EMPTY_WARNING)
}

/// One startup warning per allow-list entry that equals or lies inside a deny range (the entry can never be used: deny wins). Not an error.
pub fn allow_inside_deny_warnings(allow: &[ipnet::IpNet], deny: &[ipnet::IpNet]) -> Vec<String> {
    allow
        .iter()
        .filter_map(|a| {
            let d = deny.iter().find(|d| d.contains(a))?;
            Some(format!(
                "KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS entry {a} lies inside the denied range {d}: a scope can never name it"
            ))
        })
        .collect()
}

/// Parses `KUBECLAW_APPROVAL_UI_URL` (docs/specs/2026-11-25-v2-parked-approval-notices.md A6): unset = no link; otherwise an `https` URL with a
/// host, no userinfo, no query, no fragment and no whitespace or control character (a path is allowed; one trailing `/` is dropped so the
/// link is `<url>#approval=<id>`). Anything else is a startup error naming the variable (fail closed).
pub fn parse_approval_ui_url(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<Option<String>> {
    const VAR: &str = "KUBECLAW_APPROVAL_UI_URL";
    let Some(raw) = raw else { return Ok(None) };
    let Some(s) = raw.to_str() else { anyhow::bail!("{VAR} must be UTF-8") };
    let Some(rest) = s.strip_prefix("https://") else { anyhow::bail!("{VAR} must be an https URL") };
    if s.chars().any(|c| c.is_whitespace() || c.is_control() || crate::turn::rich::is_format_char(c)) {
        anyhow::bail!("{VAR} must not contain whitespace, control or format characters");
    }
    if s.contains('\\') || s.contains('`') {
        anyhow::bail!("{VAR} must not contain a backslash or a backtick");
    }
    if s.contains('?') || s.contains('#') {
        anyhow::bail!("{VAR} must not have a query or a fragment");
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.starts_with(':') {
        anyhow::bail!("{VAR} must have a host and no userinfo");
    }
    // An explicit port must be a plain number in `u16` (`:` alone and anything after an IPv6 literal's `]` but a port are refused).
    let after_host = if authority.starts_with('[') {
        authority.split_once(']').map_or("", |(_, r)| r)
    } else {
        authority.find(':').map_or("", |i| &authority[i..])
    };
    if !after_host.is_empty() {
        let valid = after_host.strip_prefix(':').is_some_and(|p| p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok());
        if !valid {
            anyhow::bail!("{VAR} has an invalid port");
        }
    }
    Ok(Some(s.trim_end_matches('/').to_string()))
}

/// Parses `KUBECLAW_TURN_MAX_SECONDS`: unset = 3600 s; otherwise ASCII digits only (no sign, no
/// whitespace, no non-UTF-8: a lossy read would silently become the default or another number)
/// with a value in `1..=604800`. Anything else is a startup error naming the variable
/// (fail closed, never a default).
pub fn parse_turn_max(raw: Option<&std::ffi::OsStr>) -> anyhow::Result<std::time::Duration> {
    let default = crate::turn::control::DEFAULT_TURN_MAX.as_secs();
    parse_bounded_seconds("KUBECLAW_TURN_MAX_SECONDS", raw, default, 1, 604_800)
        .map(std::time::Duration::from_secs)
}

// The environment lock and cleaner of the tests below, shared with `server::params`'s tests (process environment is global).
#[cfg(test)]
pub(crate) use tests::{clear_all, ENV_LOCK};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flow_reader_service_account_is_namespace_slash_name() {
        let ok = |v: &str| parse_flow_reader_service_account(Some(v)).unwrap();
        assert_eq!(ok("kubeclaw-flow/reader"), Some("system:serviceaccount:kubeclaw-flow:reader".into()));
        assert_eq!(ok(" kc/a.b-c "), Some("system:serviceaccount:kc:a.b-c".into()));
        assert_eq!(parse_flow_reader_service_account(None).unwrap(), None);
        assert_eq!(ok(""), None);
        for bad in ["reader", "/reader", "ns/", "ns/sa/extra", "NS/sa", "ns/Sa", "ns:sa", "a.b/sa", "ns/-sa", "system:serviceaccount:ns:sa"] {
            assert!(parse_flow_reader_service_account(Some(bad)).is_err(), "{bad}");
        }
    }

    /// Env vars are process-global, so every test in this module clears
    /// the full surface first and clears it again on the way out -- the
    /// existing `from_env_requires_database_url` test predates the other
    /// five vars and would otherwise leak state into this one (or vice
    /// versa) depending on test execution order.
    const ALL_VARS: &[&str] = &[
        "KUBECLAW_JOB_RUNNER",
        "KUBECLAW_COORDINATOR_MODE",
        "KUBECLAW_UNSTABLE_ALLOW_ACTIVE",
        "KUBECLAW_UNSTABLE_TEST_HOOKS",
        "KUBECLAW_COORDINATOR_LEADER_POLL_MS",
        "KUBECLAW_COORDINATOR_SIGNAL_POLL_MS",
        "KUBECLAW_UNSTABLE_RECOVERY_TICK_MS",
        "KUBECLAW_UNSTABLE_BINARY_VERSION",
        "KUBECLAW_TURN_MAX_SECONDS",
        "KUBECLAW_TURN_TOOL_CONCURRENCY",
        "KUBECLAW_TOOL_RATIONALE",
        "KUBECLAW_PARKED_APPROVAL_NOTICES",
        "KUBECLAW_SELF_ERASE",
        "KUBECLAW_APPROVAL_NOTICE_ARGUMENTS",
        "KUBECLAW_SANDBOX_EXEC",
        "KUBECLAW_SANDBOX_WARM",
        "KUBECLAW_SANDBOX_WARM_MAX_SECONDS",
        "KUBECLAW_SANDBOX_WARM_PER_PRINCIPAL",
        "KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS",
        "KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL",
        "KUBECLAW_SANDBOX_WARM_TOTAL",
        "KUBECLAW_VOLUMES",
        "KUBECLAW_TASK_NETWORK_POLICIES",
        "KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS",
        "KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS",
        "KUBECLAW_VOLUME_MAX_MIB",
        "KUBECLAW_VOLUME_PER_PRINCIPAL",
        "KUBECLAW_VOLUME_PRINCIPAL_MAX_MIB",
        "KUBECLAW_VOLUME_TOTAL",
        "KUBECLAW_APPROVAL_UI_URL",
        "KUBECLAW_DB_MAX_CONNECTIONS",
        "KUBECLAW_AGENT_MAX_PER_TURN",
        "KUBECLAW_AGENT_MAX_DEADLINE_SECONDS",
        "KUBECLAW_AGENT_MAX_BACKGROUND",
        "KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL",
        "KUBECLAW_AGENT_MAX_PER_TASK",
        "KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS",
        "KUBECLAW_AGENT_MAX_ITERATIONS",
        "KUBECLAW_CAPABILITY_PARKED_PER_TASK",
        "KUBECLAW_CAPABILITY_PARKED_PER_USER",
        "KUBECLAW_CAPABILITY_PARKS_PER_HOUR",
        "KUBECLAW_AGENT_MAX_CHAIN_DEPTH",
        "KUBECLAW_AGENT_MAX_RUN_DEPTH",
        "KUBECLAW_AGENT_RUN_API",
        "KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL",
        "KUBECLAW_MODEL_CONTEXT_WINDOWS",
        "KUBECLAW_LLM_PROVIDERS",
        "KUBECLAW_MODEL_ROUTES",
        "KUBECLAW_MODEL_FALLBACKS",
        "KUBECLAW_LLM_HEAD_TIMEOUT_SECS",
        "KUBECLAW_MODEL_FALLBACK_COOLDOWN_SECS",
        "KUBECLAW_MODEL_PRICES",
        "KUBECLAW_RETENTION_USAGE_DAYS",
        "KUBECLAW_RETENTION_USAGE_DAILY_DAYS",
        "KUBECLAW_EGRESS_EVENT_RETENTION_DAYS",
        "KUBECLAW_RETENTION_CONVERSATION_DAYS",
        "KUBECLAW_APPROVAL_MAX_ARGS_BYTES",
        "KUBECLAW_AGENT_RUN_APPROVAL_SECONDS",
        "KUBECLAW_OIDC_CLOCK_SKEW_SECS",
        "KUBECLAW_HOOK_NOTICE_TICK_SECS",
        "KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS",
        "KUBECLAW_TASK_EVENT_TICK_SECS",
        "KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS",
        "KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS",
        "KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS",
        "KUBECLAW_GRPC_BIND",
        "KUBECLAW_DATABASE_URL",
        "KUBECLAW_BLOB_BIND",
        "KUBECLAW_ADMIN_BIND",
        "KUBECLAW_GATEWAY_BIND",
        "KUBECLAW_METRICS_BIND",
        "KUBECLAW_GATEWAY_ALLOWED_MODELS",
        "KUBECLAW_GATEWAY_MAX_TOKENS_CAP",
        "KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TURN",
        "KUBECLAW_GATEWAY_MAX_DEPTH",
        "KUBECLAW_GATEWAY_MESSAGES_SERVER_TOOLS",
        "KUBECLAW_GATEWAY_MAX_SERVICE_CALLS_PER_MINUTE",
        "KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM",
        "KUBECLAW_GATEWAY_EMBEDDINGS_PATH",
        "KUBECLAW_GATEWAY_EMBEDDINGS_MODELS",
        "KUBECLAW_GATEWAY_EMBEDDINGS_MAX_RESPONSE_BYTES",
        "KUBECLAW_GATEWAY_CHAT_UPSTREAM",
        "KUBECLAW_GATEWAY_CHAT_PATH",
        "KUBECLAW_GATEWAY_CHAT_MODELS",
        "KUBECLAW_GATEWAY_CHAT_MAX_RESPONSE_BYTES",
        "KUBECLAW_IDENTITY_TOKEN_MAX_BYTES",
        "KUBECLAW_NAMESPACE",
        "KUBECLAW_CATALOG_PATH",
        "KUBECLAW_KEYRING_PATH",
        "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
        "KUBECLAW_RESTRICTED_DNS_IP",
        "KUBECLAW_WORKSPACE_INIT_IMAGE",
        "KUBECLAW_OIDC_ISSUER",
        "KUBECLAW_OIDC_AUDIENCE",
        "KUBECLAW_BROKER_OIDC_JWKS_URL",
        "KUBECLAW_ADMIN_OIDC_AUDIENCE",
        "KUBECLAW_ADMIN_OIDC_ISSUER",
        "KUBECLAW_ADMIN_OIDC_JWKS_URL",
        "KUBECLAW_BROKER_MATRIX_VERIFY_URL",
        "KUBECLAW_BROKER_VERIFY_BASE_URL",
        "KUBECLAW_BACKGROUND_JOBS_MAX",
        "KUBECLAW_BACKGROUND_JOB_MAX_SECONDS",
        "KUBECLAW_BACKGROUND_JOB_START_SECONDS",
        "KUBECLAW_AGENT_RUN_LEASE_SECONDS",
        "KUBECLAW_AGENT_RUN_MAX_RESUMES",
        "KUBECLAW_TURN_MAX_RESUMES",
        "KUBECLAW_TURN_RESUME_MAX_AGE_SECS",
        "KUBECLAW_TOOL_SCRATCH_MAX_MIB",
        "KUBECLAW_TOOL_SHM_MAX_MIB",
        "KUBECLAW_TASK_OUTPUT_MAX_BYTES",
        "KUBECLAW_BROKER_PROXY_URL",
        "KUBECLAW_EGRESS_PROFILES_PATH",
    ];

    fn os(s: &str) -> std::ffi::OsString {
        s.into()
    }

    #[test]
    fn mode_defaults_to_single_and_empty_is_single() {
        assert_eq!(parse_mode(None).unwrap(), CoordinatorMode::Single);
        assert_eq!(parse_mode(Some(&os(""))).unwrap(), CoordinatorMode::Single);
        assert_eq!(CoordinatorMode::Single.as_str(), "single");
        assert_eq!(CoordinatorMode::Active.as_str(), "active");
    }

    #[test]
    fn active_is_accepted_without_any_other_variable() {
        assert_eq!(parse_mode(Some(&os("active"))).unwrap(), CoordinatorMode::Active);
        let lookup = |k: &str| -> Option<std::ffi::OsString> { (k == "KUBECLAW_COORDINATOR_MODE").then(|| os("active")) };
        let (m, ..) = ReplicaSettings::from_lookup(&lookup).unwrap();
        assert_eq!(m, CoordinatorMode::Active);
    }

    #[test]
    fn any_other_value_is_refused_naming_the_variable() {
        for bad in ["Active", "ha", "true", " active", "ACTIVE"] {
            let e = parse_mode(Some(&os(bad))).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_COORDINATOR_MODE"), "{bad}: {e}");
        }
    }

    #[test]
    fn the_old_gate_variable_is_ignored() {
        assert_eq!(parse_mode(None).unwrap(), CoordinatorMode::Single);
        let lookup = |k: &str| -> Option<std::ffi::OsString> {
            match k {
                "KUBECLAW_UNSTABLE_ALLOW_ACTIVE" => Some(os("1")),
                RECOVERY_TICK_VAR => Some(os("250")),
                _ => None,
            }
        };
        let (m, _, tick, ..) = ReplicaSettings::from_lookup(&lookup).unwrap();
        assert_eq!(m, CoordinatorMode::Single);
        assert_eq!(tick, std::time::Duration::from_secs(30), "the old gate no longer unlocks the hooks");
    }

    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Captured {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
        type Writer = Captured;
        fn make_writer(&'a self) -> Captured {
            self.clone()
        }
    }

    #[test]
    fn parse_drain_bounds_and_single_mode_ignores_a_valid_value() {
        use std::time::Duration;
        let logs = Captured::default();
        let sub = tracing_subscriber::fmt().with_writer(logs.clone()).with_ansi(false).finish();
        let _guard = tracing::subscriber::set_default(sub);
        let active = CoordinatorMode::Active;
        let single = CoordinatorMode::Single;
        assert_eq!(parse_drain(None, active).unwrap(), Duration::from_secs(120));
        assert_eq!(parse_drain(Some(&os("0")), active).unwrap(), Duration::ZERO);
        assert_eq!(parse_drain(Some(&os("600")), active).unwrap(), Duration::from_secs(600));
        assert_eq!(parse_drain(None, single).unwrap(), Duration::ZERO);
        assert!(logs.0.lock().unwrap().is_empty(), "an unset value logs nothing");
        for mode in [active, single] {
            for bad in ["601", "-1", "1.5", "", "2m"] {
                let e = parse_drain(Some(&os(bad)), mode).unwrap_err().to_string();
                assert!(e.contains("KUBECLAW_COORDINATOR_DRAIN_SECONDS"), "{mode:?} {bad}: {e}");
            }
        }
        assert_eq!(parse_drain(Some(&os("30")), single).unwrap(), Duration::ZERO);
        let text = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
        assert_eq!(text.matches("is ignored in single mode").count(), 1, "{text}");
    }

    #[test]
    fn parse_signal_poll_bounds_and_names_the_variable() {
        use std::time::Duration;
        assert_eq!(parse_signal_poll(None).unwrap(), Duration::from_millis(2000));
        assert_eq!(parse_signal_poll(Some(&os("500"))).unwrap(), Duration::from_millis(500));
        assert_eq!(parse_signal_poll(Some(&os("10000"))).unwrap(), Duration::from_millis(10000));
        for bad in ["499", "10001", "1.5", "-1", "", "2s"] {
            let e = parse_signal_poll(Some(&os(bad))).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_COORDINATOR_SIGNAL_POLL_MS"), "{bad}: {e}");
        }
    }

    #[test]
    fn parse_peer_connect_bounds_and_names_the_variable() {
        use std::time::Duration;
        assert_eq!(parse_peer_connect(None).unwrap(), Duration::from_millis(2000));
        assert_eq!(parse_peer_connect(Some(&os("500"))).unwrap(), Duration::from_millis(500));
        assert_eq!(parse_peer_connect(Some(&os("10000"))).unwrap(), Duration::from_millis(10000));
        for bad in ["499", "10001", "1.5", "-1", "", "2s"] {
            let e = parse_peer_connect(Some(&os(bad))).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_COORDINATOR_PEER_CONNECT_MS"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn leader_poll_parses_within_bounds_and_names_the_variable() {
        assert_eq!(parse_leader_poll(None).unwrap(), std::time::Duration::from_millis(2000));
        assert_eq!(parse_leader_poll(Some(&os("500"))).unwrap(), std::time::Duration::from_millis(500));
        assert_eq!(parse_leader_poll(Some(&os("10000"))).unwrap(), std::time::Duration::from_millis(10000));
        for bad in ["499", "10001", "abc"] {
            let e = parse_leader_poll(Some(&os(bad))).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_COORDINATOR_LEADER_POLL_MS"), "{bad}: {e}");
        }
    }

    #[test]
    fn recovery_tick_defaults_per_mode_and_is_bounded() {
        use std::time::Duration;
        assert_eq!(parse_recovery_tick(None, CoordinatorMode::Single).unwrap(), Duration::from_secs(30));
        assert_eq!(parse_recovery_tick(None, CoordinatorMode::Active).unwrap(), Duration::from_secs(5));
        assert_eq!(parse_recovery_tick(Some(&os("100")), CoordinatorMode::Active).unwrap(), Duration::from_millis(100));
        assert_eq!(parse_recovery_tick(Some(&os("60000")), CoordinatorMode::Single).unwrap(), Duration::from_secs(60));
        for bad in ["99", "60001", "abc", ""] {
            let e = parse_recovery_tick(Some(&os(bad)), CoordinatorMode::Active).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_UNSTABLE_RECOVERY_TICK_MS"), "{bad}: {e}");
        }
    }

    fn hooks_lookup(hooks: Option<&'static str>) -> impl Fn(&str) -> Option<std::ffi::OsString> {
        move |k: &str| -> Option<std::ffi::OsString> {
            match k {
                TEST_HOOKS_VAR => hooks.map(os),
                RECOVERY_TICK_VAR => Some(os("250")),
                BINARY_VERSION_VAR => Some(os("0.0.1")),
                _ => None,
            }
        }
    }

    #[test]
    fn the_hooks_are_ignored_without_test_hooks() {
        use std::time::Duration;
        for hooks in [None, Some("0"), Some("true"), Some("")] {
            let (_, _, tick, version, _) = ReplicaSettings::from_lookup(&hooks_lookup(hooks)).unwrap();
            assert_eq!((tick, version), (Duration::from_secs(30), None), "{hooks:?}");
        }
    }

    #[test]
    fn the_hooks_apply_with_test_hooks() {
        use std::time::Duration;
        let (_, _, tick, version, _) = ReplicaSettings::from_lookup(&hooks_lookup(Some("1"))).unwrap();
        assert_eq!((tick, version), (Duration::from_millis(250), Some("0.0.1".to_string())));
    }

    pub(crate) fn clear_all() {
        for v in ALL_VARS {
            std::env::remove_var(v);
        }
    }

    /// `std::env::set_var`/`remove_var` are process-global, and Rust runs
    /// `#[test]`s in this module concurrently by default -- without this,
    /// two of these tests race on the same variables and fail
    /// nondeterministically depending on interleaving, not on any real
    /// defect in `from_env`. Every test below takes this lock for its
    /// entire body before touching an env var.
    pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn from_env_parses_the_metrics_bind() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k");
        std::env::set_var("KUBECLAW_NAMESPACE", "ns");
        std::env::set_var("KUBECLAW_CATALOG_PATH", "/c.json");
        std::env::set_var("KUBECLAW_KEYRING_PATH", "/k.json");
        std::env::set_var("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic");
        std::env::set_var("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1");
        std::env::set_var("KUBECLAW_WORKSPACE_INIT_IMAGE", "img");
        assert_eq!(CoordinatorConfig::from_env().unwrap().metrics_bind, None);
        std::env::set_var("KUBECLAW_METRICS_BIND", "");
        assert_eq!(CoordinatorConfig::from_env().unwrap().metrics_bind, None);
        std::env::set_var("KUBECLAW_METRICS_BIND", "0.0.0.0:9004");
        assert_eq!(CoordinatorConfig::from_env().unwrap().metrics_bind, Some("0.0.0.0:9004".parse().unwrap()));
        std::env::set_var("KUBECLAW_METRICS_BIND", "[::]:9004");
        assert_eq!(CoordinatorConfig::from_env().unwrap().metrics_bind, Some("[::]:9004".parse().unwrap()));
        std::env::set_var("KUBECLAW_METRICS_BIND", "not-an-address");
        let err = CoordinatorConfig::from_env().unwrap_err().to_string();
        assert!(err.contains("KUBECLAW_METRICS_BIND"), "{err}");
        clear_all();
    }

    #[test]
    fn from_env_defaults_the_gateway_bind_to_9003_not_the_admin_port() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k");
        std::env::set_var("KUBECLAW_NAMESPACE", "ns");
        std::env::set_var("KUBECLAW_CATALOG_PATH", "/c.json");
        std::env::set_var("KUBECLAW_KEYRING_PATH", "/k.json");
        std::env::set_var("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic");
        std::env::set_var("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1");
        std::env::set_var("KUBECLAW_WORKSPACE_INIT_IMAGE", "img");
        let cfg = CoordinatorConfig::from_env().unwrap();
        assert_eq!(cfg.gateway_bind, "0.0.0.0:9003".parse().unwrap());
        assert_ne!(cfg.gateway_bind, cfg.admin_bind);
        // Positive control: the env var overrides the default.
        std::env::set_var("KUBECLAW_GATEWAY_BIND", "127.0.0.1:19003");
        let cfg = CoordinatorConfig::from_env().unwrap();
        assert_eq!(cfg.gateway_bind, "127.0.0.1:19003".parse().unwrap());
        // A garbage gateway number fails startup.
        std::env::set_var("KUBECLAW_GATEWAY_MAX_DEPTH", "0");
        assert!(CoordinatorConfig::from_env().is_err());
        clear_all();
    }

    #[test]
    fn oidc_clock_skew_defaults_to_60_and_accepts_0_through_300_digits_only() {
        use std::ffi::OsStr;
        let p = |s: &str| parse_oidc_clock_skew(Some(OsStr::new(s)));
        assert_eq!(parse_oidc_clock_skew(None).unwrap(), 60);
        assert_eq!(p("0").unwrap(), 0);
        assert_eq!(p("5").unwrap(), 5);
        assert_eq!(p("300").unwrap(), 300);
        for bad in ["301", "-1", "+5", "5s", "", " 5", "5 ", "1e2", "0x10", "99999999999999999999"] {
            let err = p(bad).unwrap_err().to_string();
            assert!(err.contains("KUBECLAW_OIDC_CLOCK_SKEW_SECS"), "{bad:?}: {err}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert!(parse_oidc_clock_skew(Some(OsStr::from_bytes(&[0x35, 0xff]))).is_err(), "non-UTF-8");
        }
    }

    /// The three test-only tick knobs: the defaults are the shipped constants (production behaviour unchanged), an in-range value
    /// overrides, and anything else (0, above the ceiling, signs, whitespace, units, non-UTF-8) is an error naming the variable.
    #[test]
    fn tick_knobs_default_to_the_shipped_constants_and_accept_only_digits_in_range() {
        use std::ffi::OsStr;
        type Parse = fn(Option<&OsStr>) -> anyhow::Result<u64>;
        let cases: [(&str, Parse, u64, u64); 3] = [
            ("KUBECLAW_HOOK_NOTICE_TICK_SECS", parse_hook_notice_tick, crate::hook_notice::TICK.as_secs(), 60),
            ("KUBECLAW_TASK_EVENT_TICK_SECS", parse_task_event_tick, crate::task::events::TASK_EVENT_TICK.as_secs(), 60),
            (
                "KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS",
                parse_capability_probe_interval,
                crate::capability::probe::ProbeConfig::default().interval.as_secs(),
                300,
            ),
        ];
        assert_eq!(DEFAULT_HOOK_NOTICE_TICK_SECS, 10);
        assert_eq!(DEFAULT_TASK_EVENT_TICK_SECS, 5);
        assert_eq!(DEFAULT_CAPABILITY_PROBE_INTERVAL_SECS, 30);
        for (var, parse, shipped, max) in cases {
            assert_eq!(parse(None).unwrap(), shipped, "{var}: unset is the shipped constant");
            let p = |s: &str| parse(Some(OsStr::new(s)));
            assert_eq!(p("1").unwrap(), 1, "{var}: the floor");
            assert_eq!(p("2").unwrap(), 2, "{var}");
            assert_eq!(p(&max.to_string()).unwrap(), max, "{var}: the ceiling");
            let above = (max + 1).to_string();
            for bad in ["0", above.as_str(), "-1", "+2", "2s", "", " 2", "2 ", "2.5", "1e1", "0x10", "\u{664}", "99999999999999999999"] {
                let err = p(bad).unwrap_err().to_string();
                assert!(err.contains(var), "{var} {bad:?}: {err}");
            }
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                assert!(parse(Some(OsStr::from_bytes(&[0x32, 0xff]))).is_err(), "{var}: non-UTF-8");
            }
        }
    }

    #[test]
    fn from_env_reads_the_tick_knobs_and_defaults_them() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        for (k, v) in [
            ("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k"),
            ("KUBECLAW_NAMESPACE", "ns"),
            ("KUBECLAW_CATALOG_PATH", "/c.json"),
            ("KUBECLAW_KEYRING_PATH", "/k.json"),
            ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic"),
            ("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1"),
            ("KUBECLAW_WORKSPACE_INIT_IMAGE", "img"),
        ] {
            std::env::set_var(k, v);
        }
        let cfg = CoordinatorConfig::from_env().unwrap();
        assert_eq!(
            (cfg.hook_notice_tick_secs, cfg.task_event_tick_secs, cfg.capability_probe_interval_secs),
            (10, 5, 30),
            "unset: the production ticks"
        );
        std::env::set_var("KUBECLAW_HOOK_NOTICE_TICK_SECS", "2");
        std::env::set_var("KUBECLAW_TASK_EVENT_TICK_SECS", "3");
        std::env::set_var("KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS", "5");
        let cfg = CoordinatorConfig::from_env().unwrap();
        assert_eq!(
            (cfg.hook_notice_tick_secs, cfg.task_event_tick_secs, cfg.capability_probe_interval_secs),
            (2, 3, 5),
            "the variables reach the config"
        );
        for var in ["KUBECLAW_HOOK_NOTICE_TICK_SECS", "KUBECLAW_TASK_EVENT_TICK_SECS", "KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS"] {
            let good = std::env::var(var).unwrap();
            std::env::set_var(var, "0");
            let err = CoordinatorConfig::from_env().unwrap_err().to_string();
            assert!(err.contains(var), "a bad value aborts startup naming the variable: {err}");
            std::env::set_var(var, good);
        }
        clear_all();
    }

    #[test]
    fn from_env_requires_database_url() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var("KUBECLAW_GRPC_BIND", "127.0.0.1:19000");
        let err =
            CoordinatorConfig::from_env().expect_err("must fail without KUBECLAW_DATABASE_URL");
        assert!(err.to_string().contains("KUBECLAW_DATABASE_URL"));
        clear_all();
    }

    #[test]
    fn from_env_reads_the_full_manifest_env_surface() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var("KUBECLAW_GRPC_BIND", "0.0.0.0:9000");
        std::env::set_var(
            "KUBECLAW_DATABASE_URL",
            "postgres://u:p@postgres:5432/kubeclaw",
        );
        std::env::set_var("KUBECLAW_BLOB_BIND", "0.0.0.0:9001");
        std::env::set_var("KUBECLAW_ADMIN_BIND", "0.0.0.0:9002");
        std::env::set_var("KUBECLAW_NAMESPACE", "kubeclaw-e2e");
        std::env::set_var("KUBECLAW_CATALOG_PATH", "/etc/kubeclaw/catalog.json");
        std::env::set_var("KUBECLAW_KEYRING_PATH", "/etc/kubeclaw/keyring.json");
        std::env::set_var(
            "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
            "http://broker.kubeclaw-e2e.svc.cluster.local:8443/anthropic",
        );
        std::env::set_var("KUBECLAW_RESTRICTED_DNS_IP", "10.96.0.53");
        std::env::set_var("KUBECLAW_WORKSPACE_INIT_IMAGE", "kubeclaw-coordinator:e2e");

        let config = CoordinatorConfig::from_env().expect("every required var is set");
        assert_eq!(config.namespace, "kubeclaw-e2e");
        assert_eq!(
            config.catalog_path,
            std::path::PathBuf::from("/etc/kubeclaw/catalog.json")
        );
        assert_eq!(
            config.keyring_path,
            std::path::PathBuf::from("/etc/kubeclaw/keyring.json")
        );
        assert_eq!(
            config.broker_anthropic_base_url,
            "http://broker.kubeclaw-e2e.svc.cluster.local:8443/anthropic"
        );
        assert_eq!(config.blob_bind, "0.0.0.0:9001".parse().unwrap());
        assert_eq!(config.admin_bind, "0.0.0.0:9002".parse().unwrap());
        assert_eq!(config.restricted_dns_ip, "10.96.0.53");
        assert_eq!(config.workspace_init_image, "kubeclaw-coordinator:e2e");
        clear_all();
    }

    #[test]
    fn from_env_requires_workspace_init_image() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var(
            "KUBECLAW_DATABASE_URL",
            "postgres://u:p@postgres:5432/kubeclaw",
        );
        std::env::set_var("KUBECLAW_NAMESPACE", "kubeclaw-e2e");
        std::env::set_var("KUBECLAW_CATALOG_PATH", "/etc/kubeclaw/catalog.json");
        std::env::set_var("KUBECLAW_KEYRING_PATH", "/etc/kubeclaw/keyring.json");
        std::env::set_var(
            "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
            "http://broker.kubeclaw-e2e.svc.cluster.local:8443/anthropic",
        );
        std::env::set_var("KUBECLAW_RESTRICTED_DNS_IP", "10.96.0.53");
        let err = CoordinatorConfig::from_env()
            .expect_err("must fail without KUBECLAW_WORKSPACE_INIT_IMAGE");
        assert!(err.to_string().contains("KUBECLAW_WORKSPACE_INIT_IMAGE"));
        clear_all();
    }

    /// Sets the variables `from_env` needs so a test can vary the task network policy ones alone.
    fn set_required_env() {
        for (k, v) in [
            ("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k"),
            ("KUBECLAW_NAMESPACE", "ns"),
            ("KUBECLAW_CATALOG_PATH", "/c.json"),
            ("KUBECLAW_KEYRING_PATH", "/k.json"),
            ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic"),
            ("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1"),
            ("KUBECLAW_WORKSPACE_INIT_IMAGE", "img"),
        ] {
            std::env::set_var(k, v);
        }
    }

    fn net(s: &str) -> ipnet::IpNet {
        s.parse().unwrap()
    }

    #[test]
    fn task_network_policy_defaults_and_bounds() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        set_required_env();
        let c = CoordinatorConfig::from_env().unwrap();
        assert!(!c.task_network_policies);
        assert_eq!(c.task_network_policy_deny_cidrs, builtin_deny_cidrs(), "unset: only the built-in ranges");
        std::env::set_var("KUBECLAW_TASK_NETWORK_POLICIES", "1");
        let err = CoordinatorConfig::from_env().unwrap_err().to_string();
        assert!(err.contains("KUBECLAW_TASK_NETWORK_POLICIES"), "{err}");
        std::env::set_var("KUBECLAW_TASK_NETWORK_POLICIES", "false");
        assert!(!CoordinatorConfig::from_env().unwrap().task_network_policies);
        std::env::set_var("KUBECLAW_TASK_NETWORK_POLICIES", "true");
        std::env::set_var("KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS", "10.0.0.0/8");
        assert!(CoordinatorConfig::from_env().unwrap().task_network_policies);
        clear_all();
    }

    fn parse_policy(vars: &[(&str, &str)]) -> anyhow::Result<(bool, Vec<ipnet::IpNet>, Vec<ipnet::IpNet>)> {
        let owned: Vec<(String, std::ffi::OsString)> = vars.iter().map(|(k, v)| (k.to_string(), std::ffi::OsString::from(v))).collect();
        parse_task_network_policy(&|k| owned.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()))
    }

    #[test]
    fn allow_list_parses_like_the_deny_list() {
        const ALLOW: &str = "KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS";
        let deny = ("KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS", "10.0.0.0/8");
        for gate in ["true", "false"] {
            let g = ("KUBECLAW_TASK_NETWORK_POLICIES", gate);
            assert!(parse_policy(&[g, deny]).unwrap().2.is_empty(), "unset");
            assert!(parse_policy(&[g, deny, (ALLOW, "")]).unwrap().2.is_empty(), "empty");
            assert_eq!(parse_policy(&[g, deny, (ALLOW, "192.0.2.0/24")]).unwrap().2, vec![net("192.0.2.0/24")]);
            assert_eq!(parse_policy(&[g, deny, (ALLOW, "2001:db8::/32")]).unwrap().2, vec![net("2001:db8::/32")]);
        }
        let many = |n: usize| (0..n).map(|i| format!("198.51.{i}.0/24")).collect::<Vec<_>>().join(",");
        assert_eq!(parse_policy(&[deny, (ALLOW, &many(64))]).unwrap().2.len(), 64);
        assert!(parse_policy(&[deny, (ALLOW, &many(65))]).unwrap_err().to_string().contains(ALLOW));
        for bad in ["192.0.2.1/24", "nonsense", "192.0.2.0/24,", ",192.0.2.0/24"] {
            for gate in ["true", "false"] {
                let err = parse_policy(&[("KUBECLAW_TASK_NETWORK_POLICIES", gate), deny, (ALLOW, bad)]).unwrap_err().to_string();
                assert!(err.contains(ALLOW), "{bad}: {err}");
            }
        }
        use std::os::unix::ffi::OsStringExt;
        let bytes = std::ffi::OsString::from_vec(vec![0xff, 0xfe]);
        let err = parse_task_network_policy(&|k| match k {
            ALLOW => Some(bytes.clone()),
            "KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS" => Some("10.0.0.0/8".into()),
            _ => None,
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains(ALLOW), "{err}");
        let got = parse_policy(&[deny, (ALLOW, "198.51.100.0/24, 192.0.2.0/24,198.51.100.0/24")]).unwrap().2;
        assert_eq!(got, vec![net("192.0.2.0/24"), net("198.51.100.0/24")], "sorted and deduplicated");
        let (_, deny_list, allow) = parse_policy(&[deny, (ALLOW, "192.0.2.0/24")]).unwrap();
        assert!(deny_list.contains(&net("169.254.0.0/16")) && allow.iter().all(|a| !deny_list.contains(a)), "built-ins stay out of the allow list");
    }

    #[test]
    fn gate_on_with_an_empty_allow_list_is_not_a_startup_error() {
        let gate = ("KUBECLAW_TASK_NETWORK_POLICIES", "true");
        let (on, _, allow) = parse_policy(&[gate, ("KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS", "10.0.0.0/8")]).unwrap();
        assert!(on && allow.is_empty());
        let err = parse_policy(&[gate]).unwrap_err().to_string();
        assert!(err.contains("needs KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS"), "{err}");
    }

    #[test]
    fn allow_list_warning_table() {
        let some = [net("192.0.2.0/24")];
        assert_eq!(allow_list_warning(false, &[]), None);
        assert_eq!(allow_list_warning(false, &some), None);
        assert_eq!(allow_list_warning(true, &[]), Some(ALLOW_LIST_EMPTY_WARNING));
        assert_eq!(allow_list_warning(true, &some), None);
    }

    #[test]
    fn an_allow_entry_inside_a_deny_range_warns_and_is_not_an_error() {
        let deny = merge_deny_cidrs(vec![net("10.0.0.0/8")]);
        assert!(allow_inside_deny_warnings(&[net("192.0.2.0/24")], &deny).is_empty());
        let w = allow_inside_deny_warnings(&[net("10.1.0.0/16"), net("192.0.2.0/24"), net("10.0.0.0/8"), net("169.254.1.0/24")], &deny);
        assert_eq!(w.len(), 3, "{w:?}");
        assert!(w[0].contains("10.1.0.0/16") && w[0].contains("10.0.0.0/8") && w[0].contains("KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS"));
        assert!(w[2].contains("169.254.1.0/24"));
        // Startup proceeds: the parser accepts such a list.
        let (_, _, allow) = parse_policy(&[
            ("KUBECLAW_TASK_NETWORK_POLICIES", "true"),
            ("KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS", "10.0.0.0/8"),
            ("KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS", "10.1.0.0/16"),
        ])
        .unwrap();
        assert_eq!(allow, vec![net("10.1.0.0/16")]);
    }

    #[test]
    fn debug_output_lists_the_allow_list() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        set_required_env();
        std::env::set_var("KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS", "192.0.2.0/24");
        let c = CoordinatorConfig::from_env().unwrap();
        assert_eq!(c.task_network_policy_allow_cidrs, vec![net("192.0.2.0/24")]);
        let dbg = format!("{c:?}");
        assert!(dbg.contains("task_network_policy_allow_cidrs") && dbg.contains("192.0.2.0/24"), "{dbg}");
        clear_all();
    }

    #[test]
    fn deny_cidrs_reject_host_bits_empty_entries_and_more_than_64() {
        const VAR: &str = "KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS";
        let parse = |s: &str| parse_cidr_list(VAR, Some(std::ffi::OsStr::new(s)));
        assert_eq!(parse("10.0.0.0/8, fd00::/8").unwrap(), vec![net("10.0.0.0/8"), net("fd00::/8")]);
        assert!(parse("").unwrap().is_empty());
        for bad in ["10.0.0.1/8", "fd00::1/8", "10.0.0.0/8,,172.16.0.0/12", "10.0.0.0/8,", ",10.0.0.0/8", "10.0.0.0", "nonsense", "10.0.0.0/33"] {
            let err = parse(bad).unwrap_err().to_string();
            assert!(err.contains(VAR), "{bad}: {err}");
        }
        let many = |n: usize| (0..n).map(|i| format!("10.{i}.0.0/16")).collect::<Vec<_>>().join(",");
        assert_eq!(parse(&many(64)).unwrap().len(), 64);
        let err = parse(&many(65)).unwrap_err().to_string();
        assert!(err.contains(VAR) && err.contains("64"), "{err}");
    }

    #[test]
    fn gate_on_without_deny_cidrs_is_a_startup_error() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        set_required_env();
        std::env::set_var("KUBECLAW_TASK_NETWORK_POLICIES", "true");
        let want = "KUBECLAW_TASK_NETWORK_POLICIES=true needs KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS";
        assert_eq!(CoordinatorConfig::from_env().unwrap_err().to_string(), want, "unset");
        std::env::set_var("KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS", "");
        assert_eq!(CoordinatorConfig::from_env().unwrap_err().to_string(), want, "empty");
        clear_all();
    }

    #[test]
    fn deny_list_is_parsed_even_with_the_gate_off_and_a_malformed_value_is_an_error() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        set_required_env();
        std::env::set_var("KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS", "10.0.0.0/8");
        let c = CoordinatorConfig::from_env().unwrap();
        assert!(!c.task_network_policies && c.task_network_policy_deny_cidrs.contains(&net("10.0.0.0/8")));
        std::env::set_var("KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS", "10.0.0.1/8");
        let err = CoordinatorConfig::from_env().unwrap_err().to_string();
        assert!(err.contains("KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS"), "{err}");
        clear_all();
    }

    #[test]
    fn builtin_deny_ranges_are_added_sorted_and_deduplicated() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        set_required_env();
        std::env::set_var("KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS", "127.0.0.0/8,10.0.0.0/8");
        let got = CoordinatorConfig::from_env().unwrap().task_network_policy_deny_cidrs;
        let mut want = vec![net("169.254.0.0/16"), net("127.0.0.0/8"), net("::1/128"), net("fe80::/10"), net("0.0.0.0/8"), net("fd00:ec2::254/128"), net("10.0.0.0/8")];
        want.sort();
        assert_eq!(got, want);
        assert_eq!(got.len(), 7, "127.0.0.0/8 appears once");
        clear_all();
    }

    #[test]
    fn debug_redacts_the_database_url_but_still_prints_other_fields() {
        let config = CoordinatorConfig {
            grpc_bind: "0.0.0.0:9000".parse().unwrap(),
            database_url: "postgres://u:super-secret-password@postgres:5432/kubeclaw".to_string(),
            blob_bind: "0.0.0.0:9001".parse().unwrap(),
            admin_bind: "0.0.0.0:9002".parse().unwrap(),
            gateway_bind: "0.0.0.0:9003".parse().unwrap(),
            metrics_bind: None,
            gateway: crate::gateway::GatewayConfig::from_lookup(|_| None).unwrap(),
            job_runner: JobRunnerKind::Kubernetes,
            namespace: "kubeclaw-e2e-namespace-marker".to_string(),
            catalog_path: std::path::PathBuf::from("/etc/kubeclaw/catalog.json"),
            keyring_path: std::path::PathBuf::from("/etc/kubeclaw/keyring.json"),
            broker_anthropic_base_url: "http://broker/anthropic".to_string(),
            broker_proxy_url: None,
            egress_profiles_path: None,
            egress_profiles: Default::default(),
            restricted_dns_ip: "10.96.0.53".to_string(),
            workspace_init_image: "kubeclaw-coordinator:e2e".to_string(),
            turn_max: std::time::Duration::from_secs(3600),
            approval_timeout: std::time::Duration::from_secs(120),
            agent_run_approval: std::time::Duration::from_secs(crate::turn::control::DEFAULT_AGENT_RUN_APPROVAL_SECONDS),
            approval_max_args_bytes: crate::turn::approval::DEFAULT_APPROVAL_MAX_ARGS_BYTES,
            turn_tool_concurrency: DEFAULT_TURN_TOOL_CONCURRENCY,
            tool_rationale: true,
            activity: true,
            activity_retention: crate::activity::DEFAULT_RETENTION,
            roster_max_age: std::time::Duration::from_secs(1800),
            tool_output_max_bytes: DEFAULT_TOOL_OUTPUT_MAX_BYTES,
            tool_output_scan_budget: DEFAULT_TOOL_OUTPUT_SCAN_BUDGET,
            parked_approval_notices: true,
            self_erase: false,
            approval_notice_arguments: false,
            sandbox_exec: false,
            sandbox_warm: false,
            sandbox_warm_max_seconds: DEFAULT_SANDBOX_WARM_MAX_SECONDS,
            sandbox_warm_per_principal: 2,
            sandbox_warm_task_max_seconds: DEFAULT_SANDBOX_WARM_TASK_MAX_SECONDS,
            sandbox_warm_task_per_principal: 4,
            sandbox_warm_total: 50,
            volumes: false,
            task_network_policies: false,
            task_network_policy_deny_cidrs: builtin_deny_cidrs(),
            task_network_policy_allow_cidrs: Vec::new(),
            volume_max_mib: DEFAULT_VOLUME_MAX_MIB,
            volume_per_principal: 10,
            volume_principal_max_mib: 20_480,
            volume_total: 500,
            approval_ui_url: None,
            agent_max_per_turn: crate::turn::control::DEFAULT_AGENT_MAX_PER_TURN,
            db_max_connections: DEFAULT_DB_MAX_CONNECTIONS,
            agent_max_deadline_seconds: crate::turn::control::DEFAULT_AGENT_MAX_DEADLINE_SECONDS,
            agent_max_background: crate::turn::control::DEFAULT_AGENT_MAX_BACKGROUND,
            task_max_running_per_principal: crate::turn::control::DEFAULT_TASK_MAX_RUNNING_PER_PRINCIPAL,
            agent_max_per_task: crate::turn::control::DEFAULT_AGENT_MAX_PER_TASK,
            capability_tool_timeout_max_seconds: crate::turn::control::DEFAULT_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS,
            agent_max_iterations: crate::turn::control::DEFAULT_AGENT_MAX_ITERATIONS,
            capability_parked_per_task: crate::turn::control::DEFAULT_CAPABILITY_PARKED_PER_TASK,
            capability_parked_per_user: crate::turn::control::DEFAULT_CAPABILITY_PARKED_PER_USER,
            capability_parks_per_hour: crate::turn::control::DEFAULT_CAPABILITY_PARKS_PER_HOUR,
            agent_max_chain_depth: crate::turn::control::DEFAULT_AGENT_MAX_CHAIN_DEPTH,
            agent_max_run_depth: crate::turn::control::DEFAULT_AGENT_MAX_RUN_DEPTH,
            agent_run_api: false,
            agent_run_api_max_per_principal: crate::turn::control::DEFAULT_AGENT_RUN_API_MAX_PER_PRINCIPAL,
            access_grant_max_ttl_secs: None,
            model_windows: Default::default(),
            llm: Default::default(),
            oidc_issuer: None,
            oidc_clock_skew_secs: 60,
            hook_notice_tick_secs: DEFAULT_HOOK_NOTICE_TICK_SECS,
            retention_audit_days: 0,
            retention_outbox_days: 30,
            retention_task_result_days: 0,
            retention_agent_run_days: 0,
            retention_turn_days: 30,
            retention_usage_days: 90,
            retention_usage_daily_days: 400,
            retention_conversation_days: 0,
            retention_egress_event_days: 30,
            egress_tag_grace: std::time::Duration::from_millis(1500),
            model_prices: Default::default(),
            turn_recovery_max_age_secs: 900,
            turn_max_resumes: 3,
            turn_resume_max_age_secs: 3600,
            singleton_lock: true,
            mode: CoordinatorMode::Single,
            leader_poll: std::time::Duration::from_millis(2000),
            signal_poll: std::time::Duration::from_millis(2000),
            recovery_tick: crate::turn::recovery::FULL_PASS_EVERY,
            binary_version: None,
            retention_tick_secs: None,
            task_event_tick_secs: DEFAULT_TASK_EVENT_TICK_SECS,
            capability_probe_interval_secs: DEFAULT_CAPABILITY_PROBE_INTERVAL_SECS,
            oidc_audience: None,
            broker_oidc_jwks_url: None,
            admin_oidc: None,
            broker_matrix_verify_url: None,
            broker_verify_base_url: None,
            background: BackgroundConfig::default(),
            listener_tls: None,
            channel_token_max_ttl_secs: DEFAULT_CHANNEL_TOKEN_MAX_TTL_SECS,
        };
        let debug = format!("{config:?}");
        assert!(
            !debug.contains("super-secret-password"),
            "the DSN's password must never appear in Debug output: {debug}"
        );
        // Positive control: without this, a `Debug` impl that printed
        // nothing at all (or panicked and got caught elsewhere) would also
        // satisfy the assertion above for the wrong reason.
        assert!(
            debug.contains("kubeclaw-e2e-namespace-marker"),
            "an unrelated field must still print normally: {debug}"
        );
    }

    #[test]
    fn broker_proxy_url_parses_a_bare_http_authority() {
        let p = |s: &str| parse_broker_proxy_url(Some(std::ffi::OsStr::new(s)));
        assert_eq!(parse_broker_proxy_url(None).unwrap(), None, "unset = no injection");
        for (raw, host, port) in [
            ("http://broker.kubeclaw.svc.cluster.local:8443", "broker.kubeclaw.svc.cluster.local", 8443u16),
            ("http://broker.kubeclaw.svc.cluster.local:8443/", "broker.kubeclaw.svc.cluster.local", 8443),
            ("http://10.96.0.7:8443", "10.96.0.7", 8443),
            ("http://broker:80", "broker", 80), // :80 is explicit here even though `url` would drop it
        ] {
            let got = p(raw).unwrap().unwrap_or_else(|| panic!("{raw}"));
            assert_eq!((got.host.as_str(), got.port), (host, port), "{raw}");
            assert_eq!(got.to_string(), format!("{host}:{port}"));
        }
        for bad in [
            "", "broker:8443", "https://broker:8443", "http://broker", "http://broker:",
            "http://broker:0", "http://broker:65536", "http://broker:80a", "http://u:p@broker:8443",
            "http://broker:8443/path", "http://broker:8443?x=1", "http://broker:8443/#f", "http://:8443",
            "http://[::1]:8443", "http://bro ker:8443", "HTTP://broker:8443",
            "http://$(X):80", "http://broker:8443\n", "http://bro\tker:8443", "http://%41:8443", "http://broker:+8443",
            "http://broker:8443//", "http://broker.:8443", "http://.:8443", "http://..:8443", "http://a..b:8443",
            "http://.broker:8443", "http://-a:8443", "http://a-:8443", "http://a.-b.c:8443", "http://a.b-.c:8443",
        ] {
            let err = p(bad).expect_err(bad).to_string();
            assert!(err.contains("KUBECLAW_BROKER_PROXY_URL"), "{bad}: {err}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert!(parse_broker_proxy_url(Some(std::ffi::OsStr::from_bytes(&[0xff]))).is_err());
        }
    }

    #[test]
    fn retention_settings_map_each_variable_to_its_own_setting() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_all();
        set_none_mode_env("http://b/anthropic");
        std::env::set_var("KUBECLAW_JOB_RUNNER", "none");
        for (var, v) in [
            ("KUBECLAW_RETENTION_AUDIT_DAYS", "11"),
            ("KUBECLAW_RETENTION_OUTBOX_DAYS", "22"),
            ("KUBECLAW_RETENTION_TASK_RESULT_DAYS", "33"),
            ("KUBECLAW_RETENTION_AGENT_RUN_DAYS", "44"),
            ("KUBECLAW_RETENTION_TURN_DAYS", "55"),
            ("KUBECLAW_RETENTION_USAGE_DAYS", "66"),
            ("KUBECLAW_RETENTION_USAGE_DAILY_DAYS", "77"),
            ("KUBECLAW_RETENTION_CONVERSATION_DAYS", "88"),
        ] {
            std::env::set_var(var, v);
        }
        let c = CoordinatorConfig::from_env().unwrap();
        let s = crate::retention::RetentionSettings::from_config(&c);
        // Distinct values: a swapped field fails. The one outbox setting serves both outbox classes (checked in tests/retention.rs).
        assert_eq!(s, crate::retention::RetentionSettings { audit_days: 11, outbox_days: 22, task_result_days: 33, agent_run_days: 44, turn_days: 55, usage_days: 66, usage_daily_days: 77, conversation_days: 88, egress_event_days: 30 });
        clear_all();
    }

    #[test]
    fn from_env_reads_the_proxy_url_and_a_bad_one_is_a_startup_error() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_all();
        set_none_mode_env("http://b/anthropic"); // KUBECLAW_JOB_RUNNER=none needs no namespace or DNS IP
        std::env::set_var("KUBECLAW_JOB_RUNNER", "none");
        assert_eq!(CoordinatorConfig::from_env().unwrap().broker_proxy_url, None);
        std::env::set_var("KUBECLAW_BROKER_PROXY_URL", "http://broker.ns.svc.cluster.local:8443");
        let c = CoordinatorConfig::from_env().unwrap();
        assert_eq!(c.broker_proxy_url.unwrap().to_string(), "broker.ns.svc.cluster.local:8443");
        std::env::set_var("KUBECLAW_BROKER_PROXY_URL", "https://broker:8443");
        assert!(CoordinatorConfig::from_env().unwrap_err().to_string().contains("KUBECLAW_BROKER_PROXY_URL"));
        clear_all();
    }

    #[test]
    fn from_env_reads_the_egress_profiles_path_loads_the_file_and_refuses_an_empty_one() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_all();
        set_none_mode_env("http://b/anthropic");
        std::env::set_var("KUBECLAW_JOB_RUNNER", "none");
        let c = CoordinatorConfig::from_env().unwrap();
        assert_eq!(c.egress_profiles_path, None, "unset = no profiles");
        assert!(c.egress_profiles.is_empty(), "unset = nothing loaded");
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("profiles.json");
        std::fs::write(&ok, r#"{"profiles":[{"name":"scan","tools":[{"name":"nmap_scan","image":"i"}]}]}"#).unwrap();
        std::env::set_var("KUBECLAW_EGRESS_PROFILES_PATH", &ok);
        let c = CoordinatorConfig::from_env().unwrap();
        assert_eq!(c.egress_profiles_path, Some(ok.clone()));
        assert!(c.egress_profiles.binding_for("nmap_scan").is_some(), "from_env loaded the file");
        std::env::set_var("KUBECLAW_EGRESS_PROFILES_PATH", "");
        let err = CoordinatorConfig::from_env().unwrap_err().to_string();
        assert!(err.contains("KUBECLAW_EGRESS_PROFILES_PATH") && err.contains("empty"), "{err}");
        clear_all();
    }

    /// P7 through the real loader, with no database: `from_env` runs before `main` connects to Postgres, so every
    /// invalid file aborts startup here, with the path and the problem in the message.
    #[test]
    fn from_env_fails_closed_on_every_invalid_egress_profiles_file() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_all();
        set_none_mode_env("http://b/anthropic");
        std::env::set_var("KUBECLAW_JOB_RUNNER", "none");
        let dir = tempfile::tempdir().unwrap();
        let file = |profiles: serde_json::Value| Some(serde_json::json!({ "profiles": profiles }).to_string());
        let t_i = serde_json::json!({"name": "t", "image": "i"});
        let t_j = serde_json::json!({"name": "t", "image": "j"});
        let u_j = serde_json::json!({"name": "u", "image": "j"});
        // (file name, contents (None = the file does not exist), a substring the error must contain)
        let cases: Vec<(&str, Option<String>, &str)> = vec![
            ("absent.json", None, "reading the egress profiles file"),
            ("notjson.json", Some("not json".to_string()), "not valid JSON"),
            ("schema.json", Some(r#"{"profiles":3}"#.to_string()), "failed validation"),
            (
                "dupname.json",
                file(serde_json::json!([{"name": "p", "tools": [t_i]}, {"name": "p", "tools": [u_j]}])),
                "egress profile name 'p' is listed twice",
            ),
            (
                "twoprofiles.json",
                file(serde_json::json!([{"name": "p", "tools": [t_i]}, {"name": "q", "tools": [t_i]}])),
                "tool 't' is bound by two egress profiles ('p' with image 'i' and 'q' with image 'i')",
            ),
            (
                "twice.json",
                file(serde_json::json!([{"name": "p", "tools": [t_i, t_i]}])),
                "lists the binding {name: 't', image: 'i'} twice",
            ),
            (
                "twoimages.json",
                file(serde_json::json!([{"name": "p", "tools": [t_i, t_j]}])),
                "binds tool 't' to two images ('i' and 'j')",
            ),
        ];
        for (name, contents, needle) in cases {
            let path = dir.path().join(name);
            if let Some(c) = contents {
                std::fs::write(&path, c).unwrap();
            }
            std::env::set_var("KUBECLAW_EGRESS_PROFILES_PATH", &path);
            let err = format!("{:#}", CoordinatorConfig::from_env().expect_err(name));
            assert!(err.contains(name) && err.contains(needle), "{name}: expected {needle:?} in {err}");
        }
        // Control: with the variable unset the same environment starts fine, so every failure above was the file.
        std::env::remove_var("KUBECLAW_EGRESS_PROFILES_PATH");
        assert!(CoordinatorConfig::from_env().is_ok());
        clear_all();
    }

    #[test]
    fn egress_tag_grace_default_zero_and_range() {
        use std::ffi::OsStr;
        use std::time::Duration;
        let p = |s: Option<&str>| parse_egress_tag_grace(s.map(OsStr::new));
        assert_eq!(p(None).unwrap(), Duration::from_millis(1500));
        assert_eq!(p(Some("")).unwrap(), Duration::from_millis(1500));
        assert_eq!(p(Some("0")).unwrap(), Duration::ZERO);
        assert_eq!(p(Some("10000")).unwrap(), Duration::from_millis(10_000));
        for bad in ["10001", "-1", "abc", "1.5", " 7"] {
            let e = p(Some(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_EGRESS_TAG_GRACE_MS"), "{bad}: {e}");
        }
    }

    #[test]
    fn parse_egress_profiles_path_table() {
        use std::ffi::OsStr;
        assert_eq!(parse_egress_profiles_path(None).unwrap(), None);
        assert_eq!(
            parse_egress_profiles_path(Some(OsStr::new("/p.json"))).unwrap(),
            Some(std::path::PathBuf::from("/p.json"))
        );
        assert!(parse_egress_profiles_path(Some(OsStr::new(""))).is_err());
    }

    #[test]
    fn the_unset_warning_fires_for_public_or_tcp_entries_and_no_variable() {
        use kubeclaw_broker::Catalog;
        let json = |entries: serde_json::Value| Catalog::from_json(&serde_json::json!({ "entries": entries })).unwrap();
        let echo = serde_json::json!({ "id": "echo", "host": "echo", "port": 8080, "scheme": "http", "position": "header", "base_url_envs": {} });
        let public = serde_json::json!({ "id": "web", "public": { "hosts": ["api.example.org"] } });
        let tcp = serde_json::json!({ "id": "db", "tcp": { "hosts": ["db.corp.example"], "ports": [5432] } });
        let set = Some(ProxyAuthority { host: "broker".into(), port: 8443 });
        let w = proxy_unset_warning(&json(serde_json::json!([public, echo])), &None).expect("public entries and no variable warns");
        assert!(w.contains("KUBECLAW_BROKER_PROXY_URL") && w.contains("[\"web\"]") && !w.contains("db"), "{w}");
        let w = proxy_unset_warning(&json(serde_json::json!([tcp, echo])), &None).expect("tcp entries and no variable warns");
        assert!(w.contains("KUBECLAW_BROKER_PROXY_URL") && w.contains("[\"db\"]") && !w.contains("web") && !w.contains("echo"), "{w}");
        let both = proxy_unset_warning(&json(serde_json::json!([public, tcp, echo])), &None).unwrap();
        assert!(both.contains("web") && both.contains("db"), "{both}");
        assert_eq!(proxy_unset_warning(&json(serde_json::json!([public, tcp])), &set), None, "variable set");
        assert_eq!(proxy_unset_warning(&json(serde_json::json!([echo])), &None), None, "no connect entries");
    }

    /// Minimal env for a `none` coordinator: no namespace, DNS IP or init image.
    fn set_none_mode_env(base_url: &str) {
        std::env::set_var("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k");
        std::env::set_var("KUBECLAW_CATALOG_PATH", "/c.json");
        std::env::set_var("KUBECLAW_KEYRING_PATH", "/k.json");
        std::env::set_var("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", base_url);
    }

    #[test]
    fn job_runner_none_needs_no_namespace_dns_or_init_image_and_kubernetes_still_does() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        set_none_mode_env("http://b/anthropic");
        // default is kubernetes: the three are required
        let err = CoordinatorConfig::from_env().expect_err("kubernetes needs the namespace");
        assert!(err.to_string().contains("KUBECLAW_NAMESPACE"));
        std::env::set_var("KUBECLAW_JOB_RUNNER", "kubernetes");
        assert!(CoordinatorConfig::from_env().is_err());
        std::env::set_var("KUBECLAW_JOB_RUNNER", "none");
        let cfg = CoordinatorConfig::from_env().expect("none needs no cluster settings");
        assert_eq!(cfg.job_runner, JobRunnerKind::None);
        assert_eq!(cfg.namespace, "");
        // values given in none mode are still read
        std::env::set_var("KUBECLAW_NAMESPACE", "ns");
        assert_eq!(CoordinatorConfig::from_env().unwrap().namespace, "ns");
        clear_all();
    }

    #[test]
    fn an_unknown_job_runner_is_a_startup_error_naming_the_allowed_values() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        set_none_mode_env("http://b/anthropic");
        std::env::set_var("KUBECLAW_JOB_RUNNER", "fake");
        let msg = CoordinatorConfig::from_env().unwrap_err().to_string();
        assert!(msg.contains("kubernetes") && msg.contains("none"), "{msg}");
        clear_all();
    }

    #[test]
    fn the_anthropic_base_url_must_be_a_url_ending_in_anthropic() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var("KUBECLAW_JOB_RUNNER", "none");
        for bad in [
            "http://broker:8443/anthropic?q=1",
            "http://broker:8443/anthropic#f",
            "http://broker:8443/anthropic/?q=1",
            "http://broker:8443/anthropicx",
            "http://broker:8443/anthropic//",
            "http://broker:8443",
            "http://broker:8443/",
            "http://broker:8443/anthropic/v1",
            "http://broker:8443/notanthropic",
            "broker:8443/anthropic",
            "not a url",
        ] {
            set_none_mode_env(bad);
            let msg = CoordinatorConfig::from_env().expect_err(bad).to_string();
            assert!(
                msg.contains("KUBECLAW_BROKER_ANTHROPIC_BASE_URL")
                    && msg.contains("http://broker:8443/anthropic"),
                "{bad}: {msg}"
            );
        }
        for good in [
            "http://broker:8443/anthropic",
            "http://broker:8443/anthropic/",
        ] {
            set_none_mode_env(good);
            let cfg = CoordinatorConfig::from_env().expect(good);
            // normalised: the binary's strip_suffix("/anthropic") must always match
            assert_eq!(
                cfg.broker_anthropic_base_url,
                "http://broker:8443/anthropic"
            );
        }
        clear_all();
    }

    #[test]
    fn from_env_requires_namespace() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var(
            "KUBECLAW_DATABASE_URL",
            "postgres://u:p@postgres:5432/kubeclaw",
        );
        let err = CoordinatorConfig::from_env().expect_err("must fail without KUBECLAW_NAMESPACE");
        assert!(err.to_string().contains("KUBECLAW_NAMESPACE"));
        clear_all();
    }

    /// OIDC config is optional as a group -- a deployment with only local
    /// accounts must still start. The minimal required surface (from
    /// `from_env_reads_the_full_manifest_env_surface`) deliberately omits
    /// the three OIDC vars, so a passing `from_env` there is already one
    /// half of this property; this test asserts it directly (`None` when
    /// unset) and pairs it with the positive control that `from_env` does
    /// read the three vars into the right fields when they ARE set.
    #[test]
    fn oidc_config_is_optional_but_read_when_present() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var(
            "KUBECLAW_DATABASE_URL",
            "postgres://u:p@postgres:5432/kubeclaw",
        );
        std::env::set_var("KUBECLAW_NAMESPACE", "kubeclaw-e2e");
        std::env::set_var("KUBECLAW_CATALOG_PATH", "/etc/kubeclaw/catalog.json");
        std::env::set_var("KUBECLAW_KEYRING_PATH", "/etc/kubeclaw/keyring.json");
        std::env::set_var(
            "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
            "http://broker.kubeclaw-e2e.svc.cluster.local:8443/anthropic",
        );
        std::env::set_var("KUBECLAW_RESTRICTED_DNS_IP", "10.96.0.53");
        std::env::set_var("KUBECLAW_WORKSPACE_INIT_IMAGE", "kubeclaw-coordinator:e2e");

        let without_oidc = CoordinatorConfig::from_env().expect("OIDC vars are not required");
        assert_eq!(without_oidc.oidc_issuer, None);
        assert_eq!(without_oidc.oidc_audience, None);
        assert_eq!(without_oidc.broker_oidc_jwks_url, None);

        // Positive control: with the three vars set, from_env must read
        // them into the matching fields -- proving the assertions above
        // are "correctly absent", not "never wired up at all".
        std::env::set_var("KUBECLAW_OIDC_ISSUER", "https://idp.example.com");
        std::env::set_var("KUBECLAW_OIDC_AUDIENCE", "kubeclaw-web");
        std::env::set_var(
            "KUBECLAW_BROKER_OIDC_JWKS_URL",
            "http://broker.kubeclaw-e2e.svc.cluster.local:8443/oidc-jwks/jwks.json",
        );
        let with_oidc = CoordinatorConfig::from_env().expect("every required var is still set");
        assert_eq!(
            with_oidc.oidc_issuer,
            Some("https://idp.example.com".to_string())
        );
        assert_eq!(with_oidc.oidc_audience, Some("kubeclaw-web".to_string()));
        assert_eq!(
            with_oidc.broker_oidc_jwks_url,
            Some(
                "http://broker.kubeclaw-e2e.svc.cluster.local:8443/oidc-jwks/jwks.json".to_string()
            )
        );

        clear_all();
    }

    fn admin_lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn listener_tls_is_both_or_neither() {
        let get = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(ListenerTlsFiles::from_lookup(get(&[])).unwrap(), None);
        let both = ListenerTlsFiles::from_lookup(get(&[
            ("KUBECLAW_LISTENER_TLS_CERT_FILE", "/c.pem"),
            ("KUBECLAW_LISTENER_TLS_KEY_FILE", "/k.pem"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(both.cert_file, PathBuf::from("/c.pem"));
        assert_eq!(both.key_file, PathBuf::from("/k.pem"));
        let only_cert =
            ListenerTlsFiles::from_lookup(get(&[("KUBECLAW_LISTENER_TLS_CERT_FILE", "/c.pem")]));
        assert!(only_cert.unwrap_err().to_string().contains("together"));
        let only_key =
            ListenerTlsFiles::from_lookup(get(&[("KUBECLAW_LISTENER_TLS_KEY_FILE", "/k.pem")]));
        assert!(only_key.is_err());
        // An empty value counts as unset.
        let empty = ListenerTlsFiles::from_lookup(get(&[
            ("KUBECLAW_LISTENER_TLS_CERT_FILE", ""),
            ("KUBECLAW_LISTENER_TLS_KEY_FILE", ""),
        ]));
        assert_eq!(empty.unwrap(), None);
    }

    #[test]
    fn admin_oidc_issuer_or_jwks_without_an_audience_warns_naming_the_missing_variable() {
        let w = AdminOidcConfig::orphan_warning(admin_lookup(&[(
            "KUBECLAW_ADMIN_OIDC_ISSUER",
            "https://admin-idp",
        )]))
        .expect("warns");
        assert!(w.contains("KUBECLAW_ADMIN_OIDC_ISSUER"), "{w}");
        assert!(w.contains("KUBECLAW_ADMIN_OIDC_AUDIENCE"), "{w}");
        let w = AdminOidcConfig::orphan_warning(admin_lookup(&[(
            "KUBECLAW_ADMIN_OIDC_JWKS_URL",
            "http://b/jwks",
        )]))
        .expect("warns");
        assert!(w.contains("KUBECLAW_ADMIN_OIDC_JWKS_URL"), "{w}");
        // An empty audience counts as unset.
        assert!(AdminOidcConfig::orphan_warning(admin_lookup(&[
            ("KUBECLAW_ADMIN_OIDC_ISSUER", "https://admin-idp"),
            ("KUBECLAW_ADMIN_OIDC_AUDIENCE", ""),
        ]))
        .is_some());
        // Nothing set, or the audience set: silent.
        assert_eq!(AdminOidcConfig::orphan_warning(admin_lookup(&[])), None);
        assert_eq!(
            AdminOidcConfig::orphan_warning(admin_lookup(&[
                ("KUBECLAW_ADMIN_OIDC_ISSUER", "https://admin-idp"),
                ("KUBECLAW_ADMIN_OIDC_AUDIENCE", "kubeclaw-admin"),
            ])),
            None
        );
    }

    #[test]
    fn admin_oidc_is_disabled_without_an_admin_audience() {
        let got = AdminOidcConfig::from_lookup(
            admin_lookup(&[]),
            Some("https://idp"),
            Some("kubeclaw-web"),
            Some("http://b/jwks"),
        )
        .unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn admin_oidc_issuer_and_jwks_default_to_the_install_wide_values() {
        let got = AdminOidcConfig::from_lookup(
            admin_lookup(&[("KUBECLAW_ADMIN_OIDC_AUDIENCE", "kubeclaw-admin")]),
            Some("https://idp"),
            Some("kubeclaw-web"),
            Some("http://b/jwks"),
        )
        .unwrap()
        .expect("enabled");
        assert_eq!(got.audience, "kubeclaw-admin");
        assert_eq!(got.issuer, "https://idp");
        assert_eq!(got.jwks_url, "http://b/jwks");
    }

    #[test]
    fn admin_oidc_explicit_issuer_and_jwks_override_the_defaults() {
        let got = AdminOidcConfig::from_lookup(
            admin_lookup(&[
                ("KUBECLAW_ADMIN_OIDC_AUDIENCE", "kubeclaw-admin"),
                ("KUBECLAW_ADMIN_OIDC_ISSUER", "https://admin-idp"),
                ("KUBECLAW_ADMIN_OIDC_JWKS_URL", "http://b/admin-jwks"),
            ]),
            Some("https://idp"),
            Some("kubeclaw-web"),
            Some("http://b/jwks"),
        )
        .unwrap()
        .expect("enabled");
        assert_eq!(got.issuer, "https://admin-idp");
        assert_eq!(got.jwks_url, "http://b/admin-jwks");
    }

    #[test]
    fn admin_oidc_audience_equal_to_the_channel_audience_is_refused() {
        let err = AdminOidcConfig::from_lookup(
            admin_lookup(&[("KUBECLAW_ADMIN_OIDC_AUDIENCE", "kubeclaw-web")]),
            Some("https://idp"),
            Some("kubeclaw-web"),
            Some("http://b/jwks"),
        )
        .expect_err("same audience must fail startup");
        assert!(err.to_string().contains("must differ"), "{err}");
    }

    #[test]
    fn admin_oidc_with_no_issuer_or_jwks_anywhere_is_an_error() {
        let pairs = [("KUBECLAW_ADMIN_OIDC_AUDIENCE", "kubeclaw-admin")];
        let e = AdminOidcConfig::from_lookup(admin_lookup(&pairs), None, None, Some("u"))
            .expect_err("no issuer");
        assert!(e.to_string().contains("ISSUER"), "{e}");
        let e = AdminOidcConfig::from_lookup(admin_lookup(&pairs), Some("i"), None, None)
            .expect_err("no jwks");
        assert!(e.to_string().contains("JWKS_URL"), "{e}");
    }

    /// `KUBECLAW_BROKER_MATRIX_VERIFY_URL` is optional on its own (not
    /// grouped with anything) -- a deployment with no Matrix channel
    /// configured must still start with `broker_matrix_verify_url: None`,
    /// and the positive control proves `from_env` does read it into the
    /// matching field when it IS set, not merely that it's absent.
    #[test]
    fn broker_matrix_verify_url_is_optional_but_read_when_present() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var(
            "KUBECLAW_DATABASE_URL",
            "postgres://u:p@postgres:5432/kubeclaw",
        );
        std::env::set_var("KUBECLAW_NAMESPACE", "kubeclaw-e2e");
        std::env::set_var("KUBECLAW_CATALOG_PATH", "/etc/kubeclaw/catalog.json");
        std::env::set_var("KUBECLAW_KEYRING_PATH", "/etc/kubeclaw/keyring.json");
        std::env::set_var(
            "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
            "http://broker.kubeclaw-e2e.svc.cluster.local:8443/anthropic",
        );
        std::env::set_var("KUBECLAW_RESTRICTED_DNS_IP", "10.96.0.53");
        std::env::set_var("KUBECLAW_WORKSPACE_INIT_IMAGE", "kubeclaw-coordinator:e2e");

        let without_matrix =
            CoordinatorConfig::from_env().expect("the matrix verify url is not required");
        assert_eq!(without_matrix.broker_matrix_verify_url, None);

        std::env::set_var(
            "KUBECLAW_BROKER_MATRIX_VERIFY_URL",
            "http://broker.kubeclaw-e2e.svc.cluster.local:8443/matrix-verify",
        );
        let with_matrix = CoordinatorConfig::from_env().expect("every required var is still set");
        assert_eq!(
            with_matrix.broker_matrix_verify_url,
            Some("http://broker.kubeclaw-e2e.svc.cluster.local:8443/matrix-verify".to_string())
        );

        clear_all();
    }

    /// `KUBECLAW_BROKER_VERIFY_BASE_URL` is optional on its own, mirroring
    /// `broker_matrix_verify_url_is_optional_but_read_when_present` exactly:
    /// a deployment with no `signed_webhook` channel configured must still
    /// start with `broker_verify_base_url: None`, and the positive control
    /// proves `from_env` does read it into the matching field when it IS
    /// set, not merely that it's absent.
    #[test]
    fn broker_verify_base_url_is_optional_but_read_when_present() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var(
            "KUBECLAW_DATABASE_URL",
            "postgres://u:p@postgres:5432/kubeclaw",
        );
        std::env::set_var("KUBECLAW_NAMESPACE", "kubeclaw-e2e");
        std::env::set_var("KUBECLAW_CATALOG_PATH", "/etc/kubeclaw/catalog.json");
        std::env::set_var("KUBECLAW_KEYRING_PATH", "/etc/kubeclaw/keyring.json");
        std::env::set_var(
            "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
            "http://broker.kubeclaw-e2e.svc.cluster.local:8443/anthropic",
        );
        std::env::set_var("KUBECLAW_RESTRICTED_DNS_IP", "10.96.0.53");
        std::env::set_var("KUBECLAW_WORKSPACE_INIT_IMAGE", "kubeclaw-coordinator:e2e");

        let without_verify =
            CoordinatorConfig::from_env().expect("the verify base url is not required");
        assert_eq!(without_verify.broker_verify_base_url, None);

        std::env::set_var(
            "KUBECLAW_BROKER_VERIFY_BASE_URL",
            "http://broker.kubeclaw-e2e.svc.cluster.local:8443",
        );
        let with_verify = CoordinatorConfig::from_env().expect("every required var is still set");
        assert_eq!(
            with_verify.broker_verify_base_url,
            Some("http://broker.kubeclaw-e2e.svc.cluster.local:8443".to_string())
        );

        clear_all();
    }

    #[test]
    fn from_env_defaults_the_identity_token_budget_to_4096_and_rejects_nonsense() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k");
        std::env::set_var("KUBECLAW_NAMESPACE", "ns");
        std::env::set_var("KUBECLAW_CATALOG_PATH", "/c.json");
        std::env::set_var("KUBECLAW_KEYRING_PATH", "/k.json");
        std::env::set_var("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic");
        std::env::set_var("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1");
        std::env::set_var("KUBECLAW_WORKSPACE_INIT_IMAGE", "img");
        let cfg = CoordinatorConfig::from_env().unwrap();
        assert_eq!(cfg.gateway.identity_token_max_bytes, 4096);
        std::env::set_var("KUBECLAW_IDENTITY_TOKEN_MAX_BYTES", "8192");
        assert_eq!(
            CoordinatorConfig::from_env()
                .unwrap()
                .gateway
                .identity_token_max_bytes,
            8192,
            "positive control: the override applies"
        );
        for bad in ["0", "-1", "lots", ""] {
            std::env::set_var("KUBECLAW_IDENTITY_TOKEN_MAX_BYTES", bad);
            let err = CoordinatorConfig::from_env().expect_err(bad);
            assert!(
                err.to_string()
                    .contains("KUBECLAW_IDENTITY_TOKEN_MAX_BYTES"),
                "{bad}: {err}"
            );
        }
        clear_all();
    }

    #[test]
    fn run_depth_range_default_and_garbage() {
        let os = |s: &'static str| Some(std::ffi::OsStr::new(s));
        assert_eq!(parse_agent_max_run_depth(None).unwrap(), 1, "unset is 1");
        assert_eq!(parse_agent_max_run_depth(os("0")).unwrap(), 0);
        assert_eq!(parse_agent_max_run_depth(os("1")).unwrap(), 1);
        for bad in ["2", "-1", "x", "", " 1", "1.5", "01x"] {
            let e = parse_agent_max_run_depth(os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_AGENT_MAX_RUN_DEPTH"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn access_grant_max_ttl_is_optional_and_refuses_garbage() {
        let os = |s: &'static str| Some(std::ffi::OsStr::new(s));
        assert_eq!(parse_access_grant_max_ttl(None).unwrap(), None);
        assert_eq!(parse_access_grant_max_ttl(os("")).unwrap(), None);
        assert_eq!(parse_access_grant_max_ttl(os("60")).unwrap(), Some(60));
        assert_eq!(parse_access_grant_max_ttl(os("86400")).unwrap(), Some(86_400));
        for bad in ["0", "59", "-1", "+3", "1.5", " 60", "x", "4294967296"] {
            let e = parse_access_grant_max_ttl(os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn chain_depth_and_model_windows_parse_and_refuse_garbage() {
        let os = |s: &'static str| Some(std::ffi::OsStr::new(s));
        assert_eq!(parse_agent_run_api_max_per_principal(None).unwrap(), 5);
        assert_eq!(parse_agent_run_api_max_per_principal(os("1")).unwrap(), 1);
        assert_eq!(parse_agent_run_api_max_per_principal(os("20")).unwrap(), 20);
        for bad in ["0", "21", "", "-1", "+3", "3.0", " 3", "x"] {
            let e = parse_agent_run_api_max_per_principal(os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL"), "{bad:?}: {e}");
        }
        assert_eq!(parse_agent_max_chain_depth(None).unwrap(), 3);
        assert_eq!(parse_agent_max_chain_depth(os("0")).unwrap(), 0);
        assert_eq!(parse_agent_max_chain_depth(os("10")).unwrap(), 10);
        for bad in ["11", "-1", "x", "", " 2", "1.5"] {
            let e = parse_agent_max_chain_depth(os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_AGENT_MAX_CHAIN_DEPTH"), "{bad:?}: {e}");
        }
        assert!(parse_model_windows(None).unwrap().is_empty());
        assert!(parse_model_windows(os("")).unwrap().is_empty(), "an empty value deliberately means none");
        assert!(parse_model_windows(os(" ")).is_err(), "but whitespace is garbage");
        let w = parse_model_windows(os("a=64000,b/c:d=200000")).unwrap();
        assert_eq!(w.len(), 2);
        assert_eq!(w["a"], 64_000);
        assert_eq!(w["b/c:d"], 200_000);
        for bad in [
            "a", "a=", "=64000", "a=63999", "a=x", "a=-1", "a= 64000", " a=64000", "a=64000,", ",a=64000", "a=64000,,b=64000",
            "a=64000,a=70000", "a=4294967296", "a b=64000", "a=64000=1", "a=6.4e4",
        ] {
            let e = parse_model_windows(os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_MODEL_CONTEXT_WINDOWS"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn a_model_window_that_leaves_no_room_for_the_output_limit_is_refused() {
        let w = |n: u32| std::collections::HashMap::from([("m".to_string(), n)]);
        // threshold(64000) = 48000: 47999 fits, 48000 does not.
        assert!(validate_model_windows(&w(64_000), 47_999).is_ok());
        let e = validate_model_windows(&w(64_000), 48_000).unwrap_err().to_string();
        assert!(e.contains("m=64000") && e.contains("KUBECLAW_MODEL_CONTEXT_WINDOWS"), "{e}");
        assert!(validate_model_windows(&w(64_000), 128_000).is_err());
        assert!(validate_model_windows(&Default::default(), u32::MAX).is_ok(), "no entries, nothing to refuse");
        // One bad entry among good ones still refuses.
        let mixed = std::collections::HashMap::from([("big".to_string(), 600_000), ("small".to_string(), 64_000)]);
        assert!(validate_model_windows(&mixed, 50_000).unwrap_err().to_string().contains("small"));
    }

    #[test]
    fn from_env_wires_chain_depth_and_model_windows() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k");
        std::env::set_var("KUBECLAW_NAMESPACE", "ns");
        std::env::set_var("KUBECLAW_CATALOG_PATH", "/c.json");
        std::env::set_var("KUBECLAW_KEYRING_PATH", "/k.json");
        std::env::set_var("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic");
        std::env::set_var("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1");
        std::env::set_var("KUBECLAW_WORKSPACE_INIT_IMAGE", "img");
        let cfg = CoordinatorConfig::from_env().unwrap();
        assert_eq!(cfg.agent_max_chain_depth, 3);
        assert_eq!(cfg.agent_max_run_depth, 1);
        assert!(!cfg.agent_run_api);
        assert_eq!(cfg.agent_run_api_max_per_principal, 5);
        assert!(cfg.model_windows.is_empty());
        std::env::set_var("KUBECLAW_AGENT_MAX_CHAIN_DEPTH", "5");
        std::env::set_var("KUBECLAW_AGENT_MAX_RUN_DEPTH", "0");
        std::env::set_var("KUBECLAW_AGENT_RUN_API", "true");
        std::env::set_var("KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL", "20");
        std::env::set_var("KUBECLAW_MODEL_CONTEXT_WINDOWS", "m=64000");
        let cfg = CoordinatorConfig::from_env().unwrap();
        assert_eq!(cfg.agent_max_chain_depth, 5, "positive control: the overrides apply");
        assert_eq!(cfg.agent_max_run_depth, 0);
        assert!(cfg.agent_run_api);
        assert_eq!(cfg.agent_run_api_max_per_principal, 20);
        assert_eq!(cfg.model_windows["m"], 64_000);
        for (var, bad) in [
            ("KUBECLAW_AGENT_MAX_CHAIN_DEPTH", "11"),
            ("KUBECLAW_AGENT_MAX_RUN_DEPTH", "2"),
            ("KUBECLAW_AGENT_RUN_API", "TRUE"),
            ("KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL", "21"),
            ("KUBECLAW_MODEL_CONTEXT_WINDOWS", "m=oops"),
        ] {
            let good = std::env::var(var).unwrap();
            std::env::set_var(var, bad);
            let err = CoordinatorConfig::from_env().expect_err(bad);
            assert!(err.to_string().contains(var), "{bad}: {err}");
            std::env::set_var(var, good);
        }
        clear_all();
    }

    fn llm_cfg(extra: &[(&str, &str)]) -> anyhow::Result<CoordinatorConfig> {
        let mut vars: std::collections::HashMap<String, String> = [
            ("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k"),
            ("KUBECLAW_NAMESPACE", "ns"),
            ("KUBECLAW_CATALOG_PATH", "/c.json"),
            ("KUBECLAW_KEYRING_PATH", "/k.json"),
            ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic"),
            ("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1"),
            ("KUBECLAW_WORKSPACE_INIT_IMAGE", "img"),
        ]
        .iter()
        .chain(extra)
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        vars.retain(|_, v| v != "<unset>");
        CoordinatorConfig::from_lookup(&|k| vars.get(k).map(std::ffi::OsString::from))
    }

    #[test]
    fn llm_variables_parse_through_from_lookup_and_name_the_variable_when_bad() {
        let cfg = llm_cfg(&[]).unwrap();
        assert_eq!(cfg.llm, crate::llm::routing_config::LlmRouting::default());
        let cfg = llm_cfg(&[("KUBECLAW_LLM_PROVIDERS", "openai=openai_chat:chat"), ("KUBECLAW_MODEL_ROUTES", "m=openai")]).unwrap();
        assert_eq!(cfg.llm.provider_name_for("m"), "openai");
        assert_eq!(cfg.llm.providers["openai"].entry, "chat");
        let cfg = llm_cfg(&[("KUBECLAW_LLM_PROVIDERS", ""), ("KUBECLAW_MODEL_ROUTES", "")]).unwrap();
        assert!(cfg.llm.routes.is_empty(), "empty means none");
        for (var, bad) in [
            ("KUBECLAW_LLM_PROVIDERS", "x=nope:y"),
            ("KUBECLAW_MODEL_ROUTES", "m=undefined"),
            ("KUBECLAW_MODEL_FALLBACKS", "m=m"),
        ] {
            let e = llm_cfg(&[(var, bad)]).unwrap_err().to_string();
            assert!(e.contains(var), "{var}: {e}");
        }
    }

    #[test]
    fn profile_allowed_models_and_credential_ids_add_the_llm_routing_without_duplicates() {
        let cfg = llm_cfg(&[
            ("KUBECLAW_GATEWAY_ALLOWED_MODELS", "g1,routed-b"),
            ("KUBECLAW_LLM_PROVIDERS", "openai=openai_chat:chat;second=openai_chat:chat;third=anthropic:other"),
            ("KUBECLAW_MODEL_ROUTES", "routed-b=openai;routed-a=second"),
            ("KUBECLAW_GATEWAY_CHAT_UPSTREAM", "chat"),
            ("KUBECLAW_GATEWAY_CHAT_MODELS", "c"),
            ("KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM", "emb"),
            ("KUBECLAW_GATEWAY_EMBEDDINGS_MODELS", "e"),
        ])
        .unwrap();
        assert_eq!(cfg.profile_allowed_models(), ["g1", "routed-b", "routed-a"]);
        assert_eq!(cfg.llm_credential_ids(), ["anthropic", "chat", "other", "emb"]);
        let plain = llm_cfg(&[]).unwrap();
        assert_eq!(plain.llm_credential_ids(), ["anthropic"]);
    }

    #[test]
    fn profile_allowed_models_and_callable_models_include_fallback_primaries_and_targets() {
        let cfg = llm_cfg(&[
            ("KUBECLAW_LLM_PROVIDERS", "openai=openai_chat:chat"),
            ("KUBECLAW_MODEL_ROUTES", "routed-b=openai"),
            ("KUBECLAW_MODEL_FALLBACKS", "primary-x=routed-b,target-y;routed-b=target-y"),
        ])
        .unwrap();
        assert_eq!(cfg.profile_allowed_models(), ["primary-x", "routed-b", "target-y"]);
        assert_eq!(cfg.llm.models(), ["primary-x", "routed-b", "target-y"], "what callable_models is built from");
        assert_eq!(cfg.llm_credential_ids(), ["anthropic", "chat"], "a fallback adds no credential");
    }

    #[test]
    fn db_max_connections_parses_within_bounds_and_names_the_variable() {
        let os = |s: &'static str| Some(std::ffi::OsStr::new(s));
        assert_eq!(parse_db_max_connections(None).unwrap(), 10);
        assert_eq!(parse_db_max_connections(os("")).unwrap(), 10);
        assert_eq!(parse_db_max_connections(os("2")).unwrap(), 2);
        assert_eq!(parse_db_max_connections(os("25")).unwrap(), 25);
        assert_eq!(parse_db_max_connections(os("100")).unwrap(), 100);
        for bad in ["1", "0", "101", "x", "-5", " 5", "5.0"] {
            let e = parse_db_max_connections(os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_DB_MAX_CONNECTIONS"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn agent_knobs_parse_within_bounds_and_name_the_variable() {
        let os = |s: &'static str| Some(std::ffi::OsStr::new(s));
        assert_eq!(parse_agent_max_per_turn(None).unwrap(), 8);
        assert_eq!(parse_agent_max_per_turn(os("1")).unwrap(), 1);
        assert_eq!(parse_agent_max_per_turn(os("32")).unwrap(), 32);
        for bad in ["0", "33", "x", "-1", " 2", ""] {
            let e = parse_agent_max_per_turn(os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_AGENT_MAX_PER_TURN"), "{bad:?}: {e}");
        }
        assert_eq!(parse_agent_max_deadline_seconds(None).unwrap(), 3600);
        assert_eq!(parse_agent_max_deadline_seconds(os("30")).unwrap(), 30);
        assert_eq!(parse_agent_max_deadline_seconds(os("86400")).unwrap(), 86400);
        for bad in ["29", "86401", "1h", "-30"] {
            let e = parse_agent_max_deadline_seconds(os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_AGENT_MAX_DEADLINE_SECONDS"), "{bad:?}: {e}");
        }
        assert_eq!(parse_agent_max_background(None).unwrap(), 50);
        assert_eq!(parse_agent_max_background(os("1000")).unwrap(), 1000);
        for bad in ["0", "1001", "many"] {
            let e = parse_agent_max_background(os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_AGENT_MAX_BACKGROUND"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn task_max_running_per_principal_defaults_and_bounds() {
        use std::os::unix::ffi::OsStrExt;
        let os = |s: &'static str| Some(std::ffi::OsStr::new(s));
        assert_eq!(parse_task_max_running_per_principal(None).unwrap(), 20);
        assert_eq!(parse_task_max_running_per_principal(os("1")).unwrap(), 1);
        assert_eq!(parse_task_max_running_per_principal(os("500")).unwrap(), 500);
        for bad in ["0", "501", "+5", " 5", "", "5.0"] {
            let e = parse_task_max_running_per_principal(os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL"), "{bad:?}: {e}");
        }
        let bad = std::ffi::OsStr::from_bytes(&[0xff, 0xfe]);
        let e = parse_task_max_running_per_principal(Some(bad)).unwrap_err().to_string();
        assert!(e.contains("KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL"), "{e}");
    }

    #[test]
    fn agent_max_per_task_parse() {
        let os = |s: &'static str| Some(std::ffi::OsStr::new(s));
        assert_eq!(parse_agent_max_per_task(None).unwrap(), 4);
        assert_eq!(parse_agent_max_per_task(os("1")).unwrap(), 1);
        assert_eq!(parse_agent_max_per_task(os("20")).unwrap(), 20);
        for bad in ["0", "21", " 4", "+4", "4a", "\u{664}"] {
            let e = parse_agent_max_per_task(os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_AGENT_MAX_PER_TASK"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn capability_tool_timeout_max_parser() {
        let os = |s: &'static str| Some(std::ffi::OsStr::new(s));
        assert_eq!(parse_capability_tool_timeout_max(None).unwrap(), 120);
        assert_eq!(parse_capability_tool_timeout_max(os("120")).unwrap(), 120);
        assert_eq!(parse_capability_tool_timeout_max(os("3600")).unwrap(), 3600);
        for bad in ["119", "3601", "0", "+300", "-5", " 300", "300s", ""] {
            let e = parse_capability_tool_timeout_max(os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn agent_max_iterations_parser() {
        let os = |s: &'static str| Some(std::ffi::OsStr::new(s));
        assert_eq!(parse_agent_max_iterations(None).unwrap(), 25);
        assert_eq!(parse_agent_max_iterations(os("1")).unwrap(), 1);
        assert_eq!(parse_agent_max_iterations(os("100")).unwrap(), 100);
        for bad in ["0", "101", "+5", "-5", " 5", "5s", ""] {
            let e = parse_agent_max_iterations(os(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_AGENT_MAX_ITERATIONS"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn new_variables_are_in_the_env_name_list() {
        for var in ["KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS", "KUBECLAW_AGENT_MAX_ITERATIONS"] {
            assert!(ALL_VARS.contains(&var), "{var} missing from the env-name list");
        }
    }

    #[test]
    fn capability_park_parsers() {
        let os = |s: &'static str| Some(std::ffi::OsStr::new(s));
        type P = fn(Option<&std::ffi::OsStr>) -> anyhow::Result<u32>;
        let cases: [(&str, P, u32, u32); 3] = [
            ("KUBECLAW_CAPABILITY_PARKED_PER_TASK", parse_capability_parked_per_task, 1, 4),
            ("KUBECLAW_CAPABILITY_PARKED_PER_USER", parse_capability_parked_per_user, 3, 20),
            ("KUBECLAW_CAPABILITY_PARKS_PER_HOUR", parse_capability_parks_per_hour, 10, 100),
        ];
        let defaults = (
            crate::turn::control::DEFAULT_CAPABILITY_PARKED_PER_TASK,
            crate::turn::control::DEFAULT_CAPABILITY_PARKED_PER_USER,
            crate::turn::control::DEFAULT_CAPABILITY_PARKS_PER_HOUR,
        );
        assert_eq!(defaults, (1, 3, 10));
        for (name, parse, default, max) in cases {
            assert_eq!(parse(None).unwrap(), default, "{name}");
            assert_eq!(parse(os("1")).unwrap(), 1, "{name}");
            let top = max.to_string();
            assert_eq!(parse(Some(std::ffi::OsStr::new(&top))).unwrap(), max, "{name}");
            let over = (max + 1).to_string();
            let bad = ["0", over.as_str(), "", "+1", " 1", "1 ", "0x1", "1a", "\u{664}"];
            for b in bad {
                let e = parse(os_str(b)).unwrap_err().to_string();
                assert!(e.contains(name), "{name} {b:?}: {e}");
            }
        }
    }

    fn os_str(s: &str) -> Option<&std::ffi::OsStr> {
        Some(std::ffi::OsStr::new(s))
    }

    #[test]
    fn capability_variables_are_in_the_env_reference_array() {
        for v in ["KUBECLAW_CAPABILITY_PARKED_PER_TASK", "KUBECLAW_CAPABILITY_PARKED_PER_USER", "KUBECLAW_CAPABILITY_PARKS_PER_HOUR"] {
            assert!(ALL_VARS.contains(&v), "{v}");
        }
    }

    #[test]
    fn agent_run_limits_default_includes_max_per_task() {
        assert_eq!(crate::turn::control::AgentRunLimits::default().max_per_task, 4);
        assert_eq!(crate::turn::control::DEFAULT_AGENT_MAX_PER_TASK, 4);
    }

    #[test]
    fn turn_tool_concurrency_parses_within_bounds() {
        use std::ffi::OsStr;
        let p = |s: Option<&str>| parse_turn_tool_concurrency(s.map(OsStr::new));
        assert_eq!(p(None).unwrap(), 4, "unset is the default");
        assert_eq!(p(Some("1")).unwrap(), 1);
        assert_eq!(p(Some("4")).unwrap(), 4);
        assert_eq!(p(Some("8")).unwrap(), 8);
        for bad in ["0", "9", "", "-1", "+4", " 4", "4 ", "four", "4.0", "\u{664}", "\u{ff14}", "99999999999999999999"] {
            let err = p(Some(bad)).unwrap_err().to_string();
            assert!(err.contains("KUBECLAW_TURN_TOOL_CONCURRENCY"), "{bad:?}: {err}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let err = parse_turn_tool_concurrency(Some(OsStr::from_bytes(&[0x34, 0xff]))).unwrap_err().to_string();
            assert!(err.contains("KUBECLAW_TURN_TOOL_CONCURRENCY"), "non-UTF-8: {err}");
        }
    }

    #[test]
    fn parse_activity_accepts_on_off_only() {
        use std::ffi::OsStr;
        let p = |s: Option<&str>| parse_activity(s.map(OsStr::new));
        assert!(p(None).unwrap(), "unset = on");
        assert!(p(Some("on")).unwrap());
        assert!(!p(Some("off")).unwrap());
        for bad in ["", "ON", "true", " on", "off "] {
            let e = p(Some(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_ACTIVITY"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn parse_retention_days_bounds() {
        use std::ffi::OsStr;
        let p = |var: &str, s: Option<&str>, d, min, max| parse_retention_days(var, s.map(OsStr::new), d, min, max);
        // (variable, default, min, max)
        for (var, d, min, max) in [
            ("KUBECLAW_RETENTION_AUDIT_DAYS", 0, 7, 3650),
            ("KUBECLAW_RETENTION_OUTBOX_DAYS", 30, 1, 3650),
            ("KUBECLAW_RETENTION_TASK_RESULT_DAYS", 0, 1, 3650),
            ("KUBECLAW_RETENTION_AGENT_RUN_DAYS", 0, 1, 3650),
            ("KUBECLAW_RETENTION_TURN_DAYS", 30, 1, 3650),
            ("KUBECLAW_RETENTION_CONVERSATION_DAYS", 0, 1, 3650),
            ("KUBECLAW_EGRESS_EVENT_RETENTION_DAYS", 30, 1, 3650),
        ] {
            assert_eq!(p(var, None, d, min, max).unwrap(), d, "{var} unset");
            assert_eq!(p(var, Some(""), d, min, max).unwrap(), d, "{var} empty");
            assert_eq!(p(var, Some("0"), d, min, max).unwrap(), 0, "{var} zero");
            assert_eq!(p(var, Some(&min.to_string()), d, min, max).unwrap(), min);
            assert_eq!(p(var, Some("3650"), d, min, max).unwrap(), 3650);
            for bad in ["3651", "abc", "-1", "1.5", " 7", "99999999999"] {
                let e = p(var, Some(bad), d, min, max).unwrap_err().to_string();
                assert!(e.contains(var), "{var} {bad:?}: {e}");
            }
        }
        let e = p("KUBECLAW_RETENTION_AUDIT_DAYS", Some("3"), 0, 7, 3650).unwrap_err().to_string();
        assert!(e.contains("KUBECLAW_RETENTION_AUDIT_DAYS"), "{e}");
    }

    #[test]
    fn the_egress_event_retention_variable_reaches_its_setting_and_a_bad_value_aborts() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_all();
        set_none_mode_env("http://b/anthropic");
        std::env::set_var("KUBECLAW_JOB_RUNNER", "none");
        let days = |v: Option<&str>| {
            match v {
                Some(v) => std::env::set_var("KUBECLAW_EGRESS_EVENT_RETENTION_DAYS", v),
                None => std::env::remove_var("KUBECLAW_EGRESS_EVENT_RETENTION_DAYS"),
            }
            CoordinatorConfig::from_env().map(|c| crate::retention::RetentionSettings::from_config(&c).egress_event_days)
        };
        assert_eq!((days(None).unwrap(), days(Some("0")).unwrap(), days(Some("1")).unwrap(), days(Some("3650")).unwrap()), (30, 0, 1, 3650));
        for bad in ["3651", "x", "-1"] {
            assert!(days(Some(bad)).unwrap_err().to_string().contains("KUBECLAW_EGRESS_EVENT_RETENTION_DAYS"), "{bad}");
        }
        clear_all();
    }

    #[test]
    fn usage_retention_defaults_bounds_and_the_daily_floor() {
        use std::ffi::OsStr;
        let l = |s: Option<&str>| parse_retention_days("KUBECLAW_RETENTION_USAGE_DAYS", s.map(OsStr::new), 90, 1, 3650);
        assert_eq!((l(None).unwrap(), l(Some("")).unwrap(), l(Some("0")).unwrap(), l(Some("3650")).unwrap()), (90, 90, 0, 3650));
        assert!(l(Some("3651")).is_err());
        let d = |s: Option<&str>| parse_retention_usage_daily_days(s.map(OsStr::new));
        assert_eq!((d(None).unwrap(), d(Some("")).unwrap(), d(Some("0")).unwrap(), d(Some("32")).unwrap(), d(Some("3650")).unwrap()), (400, 400, 0, 32, 3650));
        for below in ["1", "31"] {
            let e = d(Some(below)).unwrap_err().to_string();
            assert_eq!(e, format!("KUBECLAW_RETENTION_USAGE_DAILY_DAYS must be at least 32 (the longest month); got {below}"));
        }
        for bad in ["3651", "abc", "-1", "1.5"] {
            assert!(d(Some(bad)).unwrap_err().to_string().contains("KUBECLAW_RETENTION_USAGE_DAILY_DAYS"), "{bad}");
        }
    }

    #[test]
    fn model_prices_unset_or_empty_is_none_and_a_bad_entry_is_a_startup_error() {
        use std::ffi::OsStr;
        assert!(parse_model_prices(None).unwrap().is_empty());
        assert!(parse_model_prices(Some(OsStr::new(""))).unwrap().is_empty());
        assert!(!parse_model_prices(Some(OsStr::new("m=1,2,3,4"))).unwrap().is_empty());
        let e = parse_model_prices(Some(OsStr::new("m=1,2,3,4;bad=1"))).unwrap_err().to_string();
        assert!(e.contains("KUBECLAW_MODEL_PRICES entry \"bad=1\""), "{e}");
    }

    #[test]
    fn usage_settings_reach_the_config_and_a_bad_value_aborts_from_env() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_all();
        set_none_mode_env("http://b/anthropic");
        std::env::set_var("KUBECLAW_JOB_RUNNER", "none");
        let c = CoordinatorConfig::from_env().unwrap();
        assert_eq!((c.retention_usage_days, c.retention_usage_daily_days, c.model_prices.is_empty()), (90, 400, true));
        std::env::set_var("KUBECLAW_MODEL_PRICES", "m=3,15,3.75,0.30");
        std::env::set_var("KUBECLAW_RETENTION_USAGE_DAILY_DAYS", "31");
        let e = CoordinatorConfig::from_env().unwrap_err().to_string();
        assert!(e.contains("at least 32"), "{e}");
        std::env::set_var("KUBECLAW_RETENTION_USAGE_DAILY_DAYS", "32");
        let c = CoordinatorConfig::from_env().unwrap();
        assert!(c.model_prices.is_priced("m"));
        std::env::set_var("KUBECLAW_MODEL_PRICES", "m=1,2");
        assert!(CoordinatorConfig::from_env().unwrap_err().to_string().contains("entry \"m=1,2\""));
        clear_all();
    }

    #[test]
    fn turn_recovery_max_age_defaults_to_900_and_rejects_out_of_range() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_all();
        set_none_mode_env("http://b/anthropic");
        std::env::set_var("KUBECLAW_JOB_RUNNER", "none");
        assert_eq!(CoordinatorConfig::from_env().unwrap().turn_recovery_max_age_secs, 900);
        for (v, want) in [("0", 0), ("86400", 86400), ("30", 30)] {
            std::env::set_var("KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS", v);
            assert_eq!(CoordinatorConfig::from_env().unwrap().turn_recovery_max_age_secs, want);
        }
        for bad in ["86401", "-1", "abc", "", "1.5"] {
            std::env::set_var("KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS", bad);
            let e = CoordinatorConfig::from_env().unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS"), "{bad:?}: {e}");
        }
        clear_all();
    }

    #[test]
    fn turn_resume_variables_default_and_reject_out_of_range() {
        let _g = ENV_LOCK.lock().unwrap();
        clear_all();
        set_none_mode_env("http://b/anthropic");
        std::env::set_var("KUBECLAW_JOB_RUNNER", "none");
        let c = CoordinatorConfig::from_env().unwrap();
        assert_eq!((c.turn_max_resumes, c.turn_resume_max_age_secs), (3, 3600));
        assert!(c.singleton_lock, "the singleton lock hook defaults on");
        assert_eq!(c.mode, CoordinatorMode::Single);
        assert_eq!(c.leader_poll, std::time::Duration::from_millis(2000));
        for (v, want) in [("0", 0), ("10", 10), ("1", 1)] {
            std::env::set_var("KUBECLAW_TURN_MAX_RESUMES", v);
            assert_eq!(CoordinatorConfig::from_env().unwrap().turn_max_resumes, want);
        }
        for bad in ["11", "-1", "abc", "", "1.5"] {
            std::env::set_var("KUBECLAW_TURN_MAX_RESUMES", bad);
            let e = CoordinatorConfig::from_env().unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_TURN_MAX_RESUMES"), "{bad:?}: {e}");
        }
        std::env::remove_var("KUBECLAW_TURN_MAX_RESUMES");
        for (v, want) in [("60", 60), ("86400", 86400), ("100", 100)] {
            std::env::set_var("KUBECLAW_TURN_RESUME_MAX_AGE_SECS", v);
            assert_eq!(CoordinatorConfig::from_env().unwrap().turn_resume_max_age_secs, want);
        }
        for bad in ["59", "0", "86401", "-1", "abc", "", "1.5"] {
            std::env::set_var("KUBECLAW_TURN_RESUME_MAX_AGE_SECS", bad);
            let e = CoordinatorConfig::from_env().unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_TURN_RESUME_MAX_AGE_SECS"), "{bad:?}: {e}");
        }
        clear_all();
    }

    #[test]
    fn parse_retention_tick_bounds() {
        use std::ffi::OsStr;
        let p = |s: Option<&str>| parse_retention_tick(s.map(OsStr::new));
        assert_eq!(p(None).unwrap(), None);
        assert_eq!(p(Some("")).unwrap(), None);
        assert_eq!(p(Some("1")).unwrap(), Some(1));
        assert_eq!(p(Some("3600")).unwrap(), Some(3600));
        for bad in ["0", "3601", "abc", "-1"] {
            let e = p(Some(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_RETENTION_TICK_SECS"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn parse_activity_retention_bounds() {
        use std::ffi::OsStr;
        let p = |s: Option<&str>| parse_activity_retention(s.map(OsStr::new));
        assert_eq!(p(None).unwrap(), std::time::Duration::from_secs(900));
        assert_eq!(p(Some("60")).unwrap(), std::time::Duration::from_secs(60));
        assert_eq!(p(Some("3600")).unwrap(), std::time::Duration::from_secs(3600));
        for bad in ["59", "3601", "abc", "", "-5", "60.5"] {
            let e = p(Some(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_ACTIVITY_RETENTION_SECS"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn parse_roster_max_age_bounds() {
        use std::ffi::OsStr;
        let p = |s: Option<&str>| parse_roster_max_age(s.map(OsStr::new));
        assert_eq!(p(None).unwrap(), std::time::Duration::from_secs(1800));
        assert_eq!(p(Some("300")).unwrap(), std::time::Duration::from_secs(300));
        assert_eq!(p(Some("86400")).unwrap(), std::time::Duration::from_secs(86400));
        for bad in ["299", "86401", "", "abc", "-1", "1.5"] {
            let e = p(Some(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_ROSTER_MAX_AGE_SECS"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn parse_tool_output_max_bytes_bounds() {
        use std::ffi::OsStr;
        let p = |s: Option<&str>| parse_tool_output_max_bytes(s.map(OsStr::new));
        assert_eq!(p(None).unwrap(), 8 * 1024 * 1024);
        assert_eq!(p(Some("65536")).unwrap(), 65536);
        assert_eq!(p(Some("67108864")).unwrap(), 67_108_864);
        for bad in ["65535", "67108865", "abc", "", "-1"] {
            let e = p(Some(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_TOOL_OUTPUT_MAX_BYTES"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn parse_tool_output_scan_budget_bounds() {
        use std::ffi::OsStr;
        use std::time::Duration;
        let p = |s: Option<&str>| parse_tool_output_scan_budget(s.map(OsStr::new));
        assert_eq!(p(None).unwrap(), Duration::from_millis(2000));
        assert_eq!(p(Some("100")).unwrap(), Duration::from_millis(100));
        assert_eq!(p(Some("10000")).unwrap(), Duration::from_millis(10_000));
        for bad in ["99", "10001", "abc", "", "-1"] {
            let e = p(Some(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_TOOL_OUTPUT_SCAN_BUDGET_MS"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn tool_rationale_parses_on_off() {
        use std::ffi::OsStr;
        let p = |s: Option<&str>| parse_tool_rationale(s.map(OsStr::new));
        assert!(p(None).unwrap(), "default on");
        assert!(p(Some("on")).unwrap());
        assert!(!p(Some("off")).unwrap());
        for bad in ["", "ON", "true", "1", " on", "off ", "yes"] {
            let err = p(Some(bad)).unwrap_err().to_string();
            assert!(err.contains("KUBECLAW_TOOL_RATIONALE"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn parked_notice_settings_parse_and_fail_closed() {
        use std::ffi::OsStr;
        let b = |v: &str, s: Option<&str>, d| parse_true_false(v, s.map(OsStr::new), d);
        assert!(b("V", None, true).unwrap());
        assert!(!b("V", None, false).unwrap());
        assert!(!b("V", Some("false"), true).unwrap());
        assert!(b("V", Some("true"), false).unwrap());
        for bad in ["", "on", "TRUE", "1", " true", "no"] {
            assert!(b("KUBECLAW_X", Some(bad), true).unwrap_err().to_string().contains("KUBECLAW_X"), "{bad:?}");
        }
        let u = |s: Option<&str>| parse_approval_ui_url(s.map(OsStr::new));
        assert_eq!(u(None).unwrap(), None);
        assert_eq!(u(Some("https://ui.example.com")).unwrap().as_deref(), Some("https://ui.example.com"));
        assert_eq!(u(Some("https://ui.example.com/kca/")).unwrap().as_deref(), Some("https://ui.example.com/kca"), "a trailing path is allowed");
        assert_eq!(u(Some("https://ui.example.com:8443/a/b")).unwrap().as_deref(), Some("https://ui.example.com:8443/a/b"));
        assert_eq!(u(Some("https://ui.example.com:65535")).unwrap().as_deref(), Some("https://ui.example.com:65535"));
        for bad in [
            "", "http://ui.example.com", "ui.example.com", "https://", "https:///x", "https://ui.example.com/?a=1", "https://ui.example.com?a",
            "https://ui.example.com/#x", "https://ui.example.com#", "https://u@ui.example.com", "https://ui .example.com", "https://ui.example.com/\n",
            "HTTPS://ui.example.com", "ftp://x", "javascript:alert(1)",
            "https://ui.example.com/a\\b", "https://ui.example.com\\@evil.example", "https://ui.example.com/`x`", "https://ui.example.com/\u{202E}x",
            "https://ui.example.com/\u{200B}", "https://ui.example.com:99999", "https://ui.example.com:", "https://ui.example.com:80a/x",
            "https://ui.example.com:-1", "https://ui.example.com:65536/x",
        ] {
            let err = u(Some(bad)).unwrap_err().to_string();
            assert!(err.contains("KUBECLAW_APPROVAL_UI_URL"), "{bad:?}: {err}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert!(parse_approval_ui_url(Some(OsStr::from_bytes(b"https://a\xff"))).is_err(), "non-UTF-8");
        }
    }

    #[test]
    fn from_env_reads_parked_notice_settings() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        for (k, v) in [
            ("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k"),
            ("KUBECLAW_NAMESPACE", "ns"),
            ("KUBECLAW_CATALOG_PATH", "/c.json"),
            ("KUBECLAW_KEYRING_PATH", "/k.json"),
            ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic"),
            ("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1"),
            ("KUBECLAW_WORKSPACE_INIT_IMAGE", "img"),
        ] {
            std::env::set_var(k, v);
        }
        let c = CoordinatorConfig::from_env().unwrap();
        assert!(c.parked_approval_notices && !c.approval_notice_arguments && c.approval_ui_url.is_none() && !c.sandbox_exec, "defaults");
        assert!(!c.self_erase, "KUBECLAW_SELF_ERASE defaults to false");
        std::env::set_var("KUBECLAW_SANDBOX_EXEC", "true");
        assert!(CoordinatorConfig::from_env().unwrap().sandbox_exec);
        std::env::set_var("KUBECLAW_SANDBOX_EXEC", "yes");
        assert!(CoordinatorConfig::from_env().unwrap_err().to_string().contains("KUBECLAW_SANDBOX_EXEC"));
        std::env::remove_var("KUBECLAW_SANDBOX_EXEC");
        assert!(!c.sandbox_warm && c.sandbox_warm_max_seconds == 3600 && c.sandbox_warm_per_principal == 2 && c.sandbox_warm_total == 50, "warm defaults");
        assert_eq!((c.sandbox_warm_task_max_seconds, c.sandbox_warm_task_per_principal), (86_400, 4), "task warm defaults");
        std::env::set_var("KUBECLAW_SANDBOX_WARM", "true");
        assert!(CoordinatorConfig::from_env().unwrap().sandbox_warm);
        std::env::set_var("KUBECLAW_SANDBOX_WARM", "1");
        assert!(CoordinatorConfig::from_env().unwrap_err().to_string().contains("KUBECLAW_SANDBOX_WARM"));
        std::env::remove_var("KUBECLAW_SANDBOX_WARM");
        for (var, lo, hi) in [
            ("KUBECLAW_SANDBOX_WARM_MAX_SECONDS", 300u64, 14_400u64),
            ("KUBECLAW_SANDBOX_WARM_PER_PRINCIPAL", 1, 10),
            ("KUBECLAW_SANDBOX_WARM_TOTAL", 1, 500),
            ("KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS", 300, 86_400),
            ("KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL", 1, 20),
        ] {
            for ok in [lo, hi] {
                std::env::set_var(var, ok.to_string());
                assert!(CoordinatorConfig::from_env().is_ok(), "{var}={ok}");
            }
            for bad in [(lo - 1).to_string(), (hi + 1).to_string(), "".into(), "+5".into(), " 5".into(), "abc".into(), "1.5".into()] {
                std::env::set_var(var, &bad);
                let err = CoordinatorConfig::from_env().unwrap_err().to_string();
                assert!(err.contains(var), "{var}={bad:?}: {err}");
            }
            std::env::remove_var(var);
        }
        std::env::set_var("KUBECLAW_SANDBOX_WARM_PER_PRINCIPAL", "7");
        std::env::set_var("KUBECLAW_SANDBOX_WARM_TOTAL", "99");
        std::env::set_var("KUBECLAW_SANDBOX_WARM_MAX_SECONDS", "7200");
        let c = CoordinatorConfig::from_env().unwrap();
        assert_eq!((c.sandbox_warm_per_principal, c.sandbox_warm_total, c.sandbox_warm_max_seconds), (7, 99, 7200));
        for var in ["KUBECLAW_SANDBOX_WARM_PER_PRINCIPAL", "KUBECLAW_SANDBOX_WARM_TOTAL", "KUBECLAW_SANDBOX_WARM_MAX_SECONDS"] {
            std::env::remove_var(var);
        }
        assert!(
            !c.volumes && c.volume_max_mib == 10_240 && c.volume_per_principal == 10 && c.volume_principal_max_mib == 20_480 && c.volume_total == 500,
            "volume defaults"
        );
        std::env::set_var("KUBECLAW_VOLUMES", "true");
        assert!(CoordinatorConfig::from_env().unwrap().volumes);
        std::env::set_var("KUBECLAW_VOLUMES", "1");
        assert!(CoordinatorConfig::from_env().unwrap_err().to_string().contains("KUBECLAW_VOLUMES"));
        std::env::remove_var("KUBECLAW_VOLUMES");
        for (var, lo, hi) in [
            ("KUBECLAW_VOLUME_MAX_MIB", 64u64, 1_048_576u64),
            ("KUBECLAW_VOLUME_PER_PRINCIPAL", 1, 100),
            ("KUBECLAW_VOLUME_PRINCIPAL_MAX_MIB", 64, 1_048_576),
            ("KUBECLAW_VOLUME_TOTAL", 1, 10_000),
        ] {
            for ok in [lo, hi] {
                std::env::set_var(var, ok.to_string());
                assert!(CoordinatorConfig::from_env().is_ok(), "{var}={ok}");
            }
            for bad in [(lo - 1).to_string(), (hi + 1).to_string(), "".into(), "+5".into(), " 5".into(), "abc".into(), "1.5".into()] {
                std::env::set_var(var, &bad);
                let err = CoordinatorConfig::from_env().unwrap_err().to_string();
                assert!(err.contains(var), "{var}={bad:?}: {err}");
            }
            std::env::remove_var(var);
        }
        std::env::set_var("KUBECLAW_VOLUME_PER_PRINCIPAL", "7");
        std::env::set_var("KUBECLAW_VOLUME_TOTAL", "99");
        std::env::set_var("KUBECLAW_VOLUME_MAX_MIB", "2048");
        std::env::set_var("KUBECLAW_VOLUME_PRINCIPAL_MAX_MIB", "4096");
        let c = CoordinatorConfig::from_env().unwrap();
        assert_eq!((c.volume_per_principal, c.volume_total, c.volume_max_mib, c.volume_principal_max_mib), (7, 99, 2048, 4096));
        for var in ["KUBECLAW_VOLUME_PER_PRINCIPAL", "KUBECLAW_VOLUME_TOTAL", "KUBECLAW_VOLUME_MAX_MIB", "KUBECLAW_VOLUME_PRINCIPAL_MAX_MIB"] {
            std::env::remove_var(var);
        }
        std::env::set_var("KUBECLAW_SELF_ERASE", "true");
        assert!(CoordinatorConfig::from_env().unwrap().self_erase);
        std::env::set_var("KUBECLAW_SELF_ERASE", "yes");
        assert!(CoordinatorConfig::from_env().unwrap_err().to_string().contains("KUBECLAW_SELF_ERASE"));
        std::env::remove_var("KUBECLAW_SELF_ERASE");
        std::env::set_var("KUBECLAW_PARKED_APPROVAL_NOTICES", "false");
        std::env::set_var("KUBECLAW_APPROVAL_NOTICE_ARGUMENTS", "true");
        std::env::set_var("KUBECLAW_APPROVAL_UI_URL", "https://ui.example.com/x");
        let c = CoordinatorConfig::from_env().unwrap();
        assert!(!c.parked_approval_notices && c.approval_notice_arguments);
        assert_eq!(c.approval_ui_url.as_deref(), Some("https://ui.example.com/x"));
        for (var, bad) in [
            ("KUBECLAW_PARKED_APPROVAL_NOTICES", "off"),
            ("KUBECLAW_APPROVAL_NOTICE_ARGUMENTS", "1"),
            ("KUBECLAW_APPROVAL_UI_URL", "http://ui.example.com"),
        ] {
            let good = std::env::var(var).unwrap();
            std::env::set_var(var, bad);
            let err = CoordinatorConfig::from_env().unwrap_err().to_string();
            assert!(err.contains(var), "{var}: {err}");
            std::env::set_var(var, good);
        }
        clear_all();
    }

    #[test]
    fn from_env_reads_tool_rationale() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        for (k, v) in [
            ("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k"),
            ("KUBECLAW_NAMESPACE", "ns"),
            ("KUBECLAW_CATALOG_PATH", "/c.json"),
            ("KUBECLAW_KEYRING_PATH", "/k.json"),
            ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic"),
            ("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1"),
            ("KUBECLAW_WORKSPACE_INIT_IMAGE", "img"),
        ] {
            std::env::set_var(k, v);
        }
        assert!(CoordinatorConfig::from_env().unwrap().tool_rationale, "unset = on");
        std::env::set_var("KUBECLAW_TOOL_RATIONALE", "off");
        assert!(!CoordinatorConfig::from_env().unwrap().tool_rationale);
        std::env::set_var("KUBECLAW_TOOL_RATIONALE", "on");
        assert!(CoordinatorConfig::from_env().unwrap().tool_rationale);
        std::env::set_var("KUBECLAW_TOOL_RATIONALE", "maybe");
        let err = CoordinatorConfig::from_env().unwrap_err().to_string();
        assert!(err.contains("KUBECLAW_TOOL_RATIONALE"), "{err}");
        clear_all();
    }

    #[test]
    fn from_env_reads_turn_tool_concurrency_and_defaults_it() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        for (k, v) in [
            ("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k"),
            ("KUBECLAW_NAMESPACE", "ns"),
            ("KUBECLAW_CATALOG_PATH", "/c.json"),
            ("KUBECLAW_KEYRING_PATH", "/k.json"),
            ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic"),
            ("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1"),
            ("KUBECLAW_WORKSPACE_INIT_IMAGE", "img"),
        ] {
            std::env::set_var(k, v);
        }
        assert_eq!(CoordinatorConfig::from_env().unwrap().turn_tool_concurrency, DEFAULT_TURN_TOOL_CONCURRENCY, "unset");
        std::env::set_var("KUBECLAW_TURN_TOOL_CONCURRENCY", "2");
        assert_eq!(CoordinatorConfig::from_env().unwrap().turn_tool_concurrency, 2, "the variable reaches the config");
        std::env::set_var("KUBECLAW_TURN_TOOL_CONCURRENCY", "9");
        let err = CoordinatorConfig::from_env().unwrap_err().to_string();
        assert!(err.contains("KUBECLAW_TURN_TOOL_CONCURRENCY"), "a bad value aborts startup naming the variable: {err}");
        std::env::remove_var("KUBECLAW_TURN_TOOL_CONCURRENCY");
        assert_eq!(CoordinatorConfig::from_env().unwrap().approval_max_args_bytes, 4000, "unset");
        std::env::set_var("KUBECLAW_APPROVAL_MAX_ARGS_BYTES", "8000");
        assert_eq!(CoordinatorConfig::from_env().unwrap().approval_max_args_bytes, 8000, "the variable reaches the config");
        std::env::set_var("KUBECLAW_APPROVAL_MAX_ARGS_BYTES", "40000");
        let err = CoordinatorConfig::from_env().unwrap_err().to_string();
        assert!(err.contains("KUBECLAW_APPROVAL_MAX_ARGS_BYTES"), "a bad value aborts startup naming the variable: {err}");
        clear_all();
    }

    #[test]
    fn approval_max_args_bytes_parses_within_bounds() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let p = |s: Option<&str>| parse_approval_max_args_bytes(s.map(OsStr::new));
        assert_eq!(p(None).unwrap(), 4000, "unset");
        assert_eq!(p(Some("1000")).unwrap(), 1000);
        assert_eq!(p(Some("32768")).unwrap(), 32768);
        assert_eq!(p(Some("8000")).unwrap(), 8000);
        for bad in ["999", "32769", "-1", " 8000", "8000 ", "", "4k", "+4000", "0"] {
            let err = p(Some(bad)).unwrap_err().to_string();
            assert!(err.contains("KUBECLAW_APPROVAL_MAX_ARGS_BYTES must be an integer between 1000 and 32768"), "{bad:?}: {err}");
        }
        let err = parse_approval_max_args_bytes(Some(OsStr::from_bytes(b"\xff"))).unwrap_err().to_string();
        assert!(err.contains("KUBECLAW_APPROVAL_MAX_ARGS_BYTES"), "non-UTF-8: {err}");
    }

    #[test]
    fn agent_run_approval_parses_within_bounds() {
        use std::ffi::OsStr;
        let p = |s: Option<&str>| parse_agent_run_approval(s.map(OsStr::new));
        assert_eq!(p(None).unwrap().as_secs(), 3600);
        assert_eq!(p(Some("60")).unwrap().as_secs(), 60);
        assert_eq!(p(Some("86400")).unwrap().as_secs(), 86400);
        for bad in ["59", "86401", "-1", " 60", "", "60s", "+60"] {
            let err = p(Some(bad)).unwrap_err().to_string();
            assert!(err.contains("KUBECLAW_AGENT_RUN_APPROVAL_SECONDS"), "{bad}: {err}");
        }
    }

    #[test]
    fn approval_timeout_parses_within_bounds() {
        use std::ffi::OsStr;
        let p = |s: Option<&str>| parse_approval_timeout(s.map(OsStr::new));
        assert_eq!(p(None).unwrap().as_secs(), 120);
        assert_eq!(p(Some("10")).unwrap().as_secs(), 10);
        assert_eq!(p(Some("3600")).unwrap().as_secs(), 3600);
        for bad in ["9", "3601", "-1", " 5", "", "5s", "+5"] {
            let err = p(Some(bad)).unwrap_err().to_string();
            assert!(err.contains("KUBECLAW_APPROVAL_TIMEOUT_SECONDS"), "{bad}: {err}");
        }
    }

    #[test]
    fn turn_max_defaults_and_validates() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::time::Duration;
        assert_eq!(parse_turn_max(None).unwrap(), Duration::from_secs(3600));
        assert_eq!(
            parse_turn_max(Some(OsStr::new("1"))).unwrap(),
            Duration::from_secs(1)
        );
        assert_eq!(
            parse_turn_max(Some(OsStr::new("604800"))).unwrap(),
            Duration::from_secs(604_800)
        );
        for bad in [
            "0",
            "604801",
            "abc",
            "-5",
            "+5",
            "",
            " 5",
            "5 ",
            "1.5",
            "0x10",
            "\u{663}",
            "99999999999999999999999",
        ] {
            let err = parse_turn_max(Some(OsStr::new(bad)))
                .expect_err(bad)
                .to_string();
            assert!(err.contains("KUBECLAW_TURN_MAX_SECONDS"), "{bad}: {err}");
        }
        // Non-UTF-8 is an error, not the default.
        let err = parse_turn_max(Some(OsStr::from_bytes(&[0x35, 0xff]))).unwrap_err();
        assert!(err.to_string().contains("KUBECLAW_TURN_MAX_SECONDS"));
    }

    #[test]
    fn from_env_refuses_a_non_utf8_or_signed_turn_max_and_accepts_a_plain_one() {
        use std::os::unix::ffi::OsStringExt;
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k");
        std::env::set_var("KUBECLAW_NAMESPACE", "ns");
        std::env::set_var("KUBECLAW_CATALOG_PATH", "/c.json");
        std::env::set_var("KUBECLAW_KEYRING_PATH", "/k.json");
        std::env::set_var("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic");
        std::env::set_var("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1");
        std::env::set_var("KUBECLAW_WORKSPACE_INIT_IMAGE", "img");
        std::env::set_var(
            "KUBECLAW_TURN_MAX_SECONDS",
            std::ffi::OsString::from_vec(vec![0x35, 0xff]),
        );
        let err = CoordinatorConfig::from_env().unwrap_err().to_string();
        assert!(err.contains("KUBECLAW_TURN_MAX_SECONDS"), "{err}");
        std::env::set_var("KUBECLAW_TURN_MAX_SECONDS", "+5");
        assert!(CoordinatorConfig::from_env().is_err());
        // Positive control: the same environment with a plain value starts.
        std::env::set_var("KUBECLAW_TURN_MAX_SECONDS", "5");
        assert_eq!(
            CoordinatorConfig::from_env().unwrap().turn_max,
            std::time::Duration::from_secs(5)
        );
        clear_all();
    }
    fn lookup(
        pairs: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&str) -> Option<std::ffi::OsString> {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| std::ffi::OsString::from(v))
        }
    }

    #[test]
    fn background_config_defaults_accepts_the_bounds_and_names_the_variable_on_every_refusal() {
        let d = BackgroundConfig::from_lookup(|_| None).unwrap();
        assert_eq!(
            d,
            BackgroundConfig {
                max_jobs: 32,
                start_seconds: 300,
                max_deadline_seconds: 86_400,
                scratch_max_mib: 2048,
                shm_max_mib: 1024,
                task_output_max_bytes: 33_554_432,
                poll_interval: BACKGROUND_POLL_INTERVAL,
                agent_run_lease: std::time::Duration::from_secs(60),
                agent_run_max_resumes: 2,
                bounds: RunnerBounds::default()
            }
        );
        assert_eq!(d, BackgroundConfig::default());
        for (var, lo, hi) in [
            ("KUBECLAW_BACKGROUND_JOBS_MAX", "1", "1000"),
            ("KUBECLAW_BACKGROUND_JOB_START_SECONDS", "10", "3600"),
            ("KUBECLAW_BACKGROUND_JOB_MAX_SECONDS", "1", "604800"),
            ("KUBECLAW_AGENT_RUN_LEASE_SECONDS", "15", "600"),
            ("KUBECLAW_AGENT_RUN_MAX_RESUMES", "0", "3"),
            ("KUBECLAW_TOOL_SCRATCH_MAX_MIB", "1", "65536"),
            ("KUBECLAW_TOOL_SHM_MAX_MIB", "1", "65536"),
            ("KUBECLAW_TASK_OUTPUT_MAX_BYTES", "1048576", "67108864"),
        ] {
            for ok in [lo, hi] {
                let got = BackgroundConfig::from_lookup(|k| (k == var).then(|| ok.into()));
                assert!(got.is_ok(), "{var}={ok}");
            }
            let below = lo.parse::<u64>().unwrap().checked_sub(1).map_or_else(|| "-1".to_string(), |n| n.to_string());
            let above = (hi.parse::<u64>().unwrap() + 1).to_string();
            for bad in [
                "",
                "+5",
                " 5",
                "5 ",
                "-1",
                "1.5",
                "0x10",
                "\u{663}",
                "abc",
                "99999999999999999999999",
                below.as_str(),
                above.as_str(),
            ] {
                let err = BackgroundConfig::from_lookup(|k| (k == var).then(|| bad.into()))
                    .unwrap_err()
                    .to_string();
                assert!(err.contains(var), "{var}={bad:?}: {err}");
            }
            use std::os::unix::ffi::OsStringExt;
            let err = BackgroundConfig::from_lookup(|k| {
                (k == var).then(|| std::ffi::OsString::from_vec(vec![0x35, 0xff]))
            })
            .unwrap_err()
            .to_string();
            assert!(err.contains(var), "non-UTF-8: {err}");
        }
        let c = BackgroundConfig::from_lookup(lookup(&[
            ("KUBECLAW_BACKGROUND_JOBS_MAX", "2"),
            ("KUBECLAW_BACKGROUND_JOB_MAX_SECONDS", "60"),
            ("KUBECLAW_TOOL_SCRATCH_MAX_MIB", "512"),
            ("KUBECLAW_TOOL_SHM_MAX_MIB", "2048"),
        ]))
        .unwrap();
        assert_eq!(
            (c.max_jobs, c.max_deadline_seconds, c.start_seconds, c.scratch_max_mib, c.shm_max_mib),
            (2, 60, 300, 512, 2048)
        );
        for bad in ["32MiB", "32 MiB", "0x2000000", "33554432.0"] {
            let err = BackgroundConfig::from_lookup(|k| (k == "KUBECLAW_TASK_OUTPUT_MAX_BYTES").then(|| bad.into()))
                .unwrap_err()
                .to_string();
            assert!(err.contains("KUBECLAW_TASK_OUTPUT_MAX_BYTES"), "{bad}: {err}");
        }
        assert_eq!(DEFAULT_TASK_OUTPUT_MAX_BYTES, 32 * 1024 * 1024);
    }

    #[test]
    fn the_shm_ceiling_defaults_to_1024_and_is_independent_of_the_scratch_ceiling() {
        assert_eq!(DEFAULT_TOOL_SHM_MAX_MIB, 1024);
        let d = BackgroundConfig::from_lookup(|_| None).unwrap();
        assert_eq!((d.scratch_max_mib, d.shm_max_mib), (2048, 1024));
        let c = BackgroundConfig::from_lookup(lookup(&[("KUBECLAW_TOOL_SCRATCH_MAX_MIB", "64")])).unwrap();
        assert_eq!((c.scratch_max_mib, c.shm_max_mib), (64, 1024), "setting one ceiling leaves the other");
    }

    #[test]
    fn effective_deadline_table() {
        let c = |max| BackgroundConfig {
            max_deadline_seconds: max,
            ..BackgroundConfig::default()
        };
        assert_eq!(
            c(86_400).effective_deadline(14_400),
            14_400,
            "below the ceiling: the manifest value"
        );
        assert_eq!(c(86_400).effective_deadline(86_400), 86_400, "equal");
        assert_eq!(
            c(86_400).effective_deadline(604_800),
            86_400,
            "above: the ceiling"
        );
        assert_eq!(c(1).effective_deadline(604_800), 1, "ceiling 1");
        assert_eq!(c(604_800).effective_deadline(1), 1, "manifest 1");
        assert_eq!(
            c(604_800).effective_deadline(604_800),
            604_800,
            "the 7-day task_deadline_max"
        );
    }

    #[test]
    fn from_env_reads_the_background_variables_into_the_coordinator_config() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        std::env::set_var("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k");
        std::env::set_var("KUBECLAW_NAMESPACE", "ns");
        std::env::set_var("KUBECLAW_CATALOG_PATH", "/c.json");
        std::env::set_var("KUBECLAW_KEYRING_PATH", "/k.json");
        std::env::set_var("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic");
        std::env::set_var("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1");
        std::env::set_var("KUBECLAW_WORKSPACE_INIT_IMAGE", "img");
        std::env::set_var("KUBECLAW_BACKGROUND_JOBS_MAX", "4");
        assert_eq!(
            CoordinatorConfig::from_env().unwrap().background.max_jobs,
            4
        );
        std::env::set_var("KUBECLAW_BACKGROUND_JOBS_MAX", "0");
        let err = CoordinatorConfig::from_env().unwrap_err().to_string();
        assert!(err.contains("KUBECLAW_BACKGROUND_JOBS_MAX"), "{err}");
        clear_all();
    }

    #[test]
    fn channel_token_max_ttl_defaults_to_a_day_and_rejects_nonsense() {
        use std::ffi::OsStr;
        assert_eq!(parse_channel_token_max_ttl(None).unwrap(), 86_400);
        assert_eq!(
            parse_channel_token_max_ttl(Some(OsStr::new("60"))).unwrap(),
            60
        );
        assert_eq!(
            parse_channel_token_max_ttl(Some(OsStr::new("3600"))).unwrap(),
            3600
        );
        for bad in ["59", "0", "", "-5", "1h", " 90", "99999999999999"] {
            let err = parse_channel_token_max_ttl(Some(OsStr::new(bad))).unwrap_err();
            assert!(
                err.to_string()
                    .contains("KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS"),
                "{bad}: {err}"
            );
        }
    }

    fn set_mandatory() {
        std::env::set_var("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k");
        std::env::set_var("KUBECLAW_NAMESPACE", "ns");
        std::env::set_var("KUBECLAW_CATALOG_PATH", "/c.json");
        std::env::set_var("KUBECLAW_KEYRING_PATH", "/k.json");
        std::env::set_var("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic");
        std::env::set_var("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1");
        std::env::set_var("KUBECLAW_WORKSPACE_INIT_IMAGE", "img");
    }

    /// `from_env` is `from_lookup` over the process environment: the default and one representative set read the same through both, a
    /// non-UTF-8 value of a string setting reads as unset, and the lookup alone decides (a conflicting process variable is ignored).
    #[test]
    fn from_lookup_matches_from_env() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let _guard = ENV_LOCK.lock().unwrap();
        clear_all();
        set_mandatory();
        let via_lookup = |extra: &[(&str, OsString)]| {
            let extra: std::collections::HashMap<String, OsString> = extra.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
            CoordinatorConfig::from_lookup(&|k| extra.get(k).cloned().or_else(|| std::env::var_os(k))).unwrap()
        };
        assert_eq!(format!("{:?}", CoordinatorConfig::from_env().unwrap()), format!("{:?}", via_lookup(&[])), "default");

        std::env::set_var("KUBECLAW_METRICS_BIND", "0.0.0.0:9004");
        std::env::set_var("KUBECLAW_RETENTION_AUDIT_DAYS", "9");
        std::env::set_var("KUBECLAW_RETENTION_TICK_SECS", "2");
        std::env::set_var("KUBECLAW_OIDC_ISSUER", "https://idp.example");
        let env = CoordinatorConfig::from_env().unwrap();
        assert_eq!(format!("{env:?}"), format!("{:?}", via_lookup(&[])), "representative set");
        assert_eq!((env.retention_audit_days, env.retention_tick_secs), (9, Some(2)));
        assert_eq!(env.oidc_issuer.as_deref(), Some("https://idp.example"));

        // The map alone decides: a non-UTF-8 string setting is unset, and the conflicting process variables are not consulted.
        let only: std::collections::HashMap<&str, OsString> = [
            ("KUBECLAW_DATABASE_URL", OsString::from("postgres://map/k")),
            ("KUBECLAW_NAMESPACE", "ns".into()),
            ("KUBECLAW_CATALOG_PATH", "/c.json".into()),
            ("KUBECLAW_KEYRING_PATH", "/k.json".into()),
            ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic".into()),
            ("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1".into()),
            ("KUBECLAW_WORKSPACE_INIT_IMAGE", "img".into()),
            ("KUBECLAW_OIDC_ISSUER", OsString::from_vec(vec![0x66, 0xff, 0x6f])),
            ("KUBECLAW_RETENTION_AUDIT_DAYS", "11".into()),
        ]
        .into_iter()
        .collect();
        let c = CoordinatorConfig::from_lookup(&|k| only.get(k).cloned()).unwrap();
        assert_eq!(c.database_url, "postgres://map/k");
        assert_eq!(c.oidc_issuer, None, "non-UTF-8 reads as unset");
        assert_eq!(c.retention_audit_days, 11, "the map wins over the process variable");
        assert_eq!(c.retention_tick_secs, None, "the process variable is not consulted");
        assert_eq!(c.metrics_bind, None);
        clear_all();
    }
}
