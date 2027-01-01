//! The coordinator's admin REST surface (architecture §8): authenticate,
//! plus a handful of endpoints authorized by the existing ceiling RBAC on
//! `admin:*` resources -- no second authorization mechanism.
//!
//! Router style follows `reference/channel-http/src/main.rs` (axum, one
//! `AppState` behind `State`, handlers returning `Result<_, StatusCode>`).

// `AdminError` is the admin surface's one error type, returned by value in every handler; its size is ratcheted, not boxed.
#![allow(clippy::result_large_err)]

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::{Json, Router};
use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, Verb};
use kubeclaw_store::identity;
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use self::access::{Access, AdminRoutes, Authed};
use self::strict::{strict_page, AdminPath, NoParams, StrictJson, StrictPage, StrictQuery};
use crate::auth::Authenticator;
use crate::channel::registry::ConnectionRegistry;

pub mod access;
pub mod codes;
pub(crate) mod envelope;
pub mod openapi;
pub use access::RouteSpec;
mod access_grant_routes;
pub mod activity_api;
mod activity_forward;
mod agent_routes;
pub mod agent_run_api;
mod api_key_routes;
pub mod approval_api;
pub mod approval_stream;
mod approval_routes;
pub mod audit_export;
mod audit_routes;
mod egress_routes;
mod export_routes;
mod binding_routes;
pub mod catalog_drift;
mod channel_instance_routes;
mod channel_token_routes;
mod conversation_routes;
pub(crate) use channel_token_routes::{audit_mint as audit_channel_token_mint, check_ttl, mint_for_entries};
mod delegated_activity;
mod delegated_api;
mod delegated_approvals;
mod delegated_audit;
mod delegated_decision;
/// Re-exported for the one test that parks a delegate decision before its grant re-check.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use delegated_decision::{set_test_pause_before_recheck, PauseHook};
mod delegated_runs;
mod delegated_stream;
mod discovery_routes;
pub(crate) mod sse;
mod run_events;
pub(crate) mod error;
pub use error::AdminError;
pub(crate) mod escalation;
pub mod grants;
mod group_routes;
mod identity_routes;
pub mod live_peer;
mod login_limiter;
mod manifest_error;
pub mod pagination;
mod permissions_routes;
mod watchers_routes;
pub(crate) mod strict;
pub use self::strict::OPEN_BODY_FIELDS;
pub(crate) mod timefmt;
pub mod run_view;
pub(crate) mod userref;
mod quota_routes;
mod registration_routes;
mod registry_routes;
mod retention_routes;
/// Re-exported so the admin CLI tests pin its 409 handling to the real message.
#[doc(hidden)]
pub use registry_routes::WORKLOAD_TAKEN_MSG;
mod role_routes;
pub(crate) mod sandbox_routes;
pub mod tool_call_api;
pub(crate) mod tool_output_rule_routes;
pub(crate) mod volume_routes;
mod schedule_routes;
mod secret_routes;
pub use channel_instance_routes::ChannelVerifiers;
/// Re-exported so the route test pins the distinct "stored, but metadata not recorded" body.
#[doc(hidden)]
pub use secret_routes::{RACED_BODY, STRANDED_BODY};
mod service_principal;
mod service_routes;
mod service_token_routes;
pub(crate) mod session_routes;
mod notice_grant_routes;
mod task_routes;
mod tool_surface_routes;
mod turn_routes;
mod usage_routes;
mod user_routes;
pub(crate) mod validation;
pub use validation::AgentLimits;

/// How long a bearer token issued by `POST /v1/session` stays valid.
const SESSION_TTL: Duration = Duration::from_secs(3600);

/// A session just issued: the bearer token and its lifetime.
struct Issued {
    token: String,
    issued_at: chrono::DateTime<chrono::Utc>,
    expires_at: chrono::DateTime<chrono::Utc>,
}

/// Bearer-token sessions, stored as rows (`kubeclaw_store::admin_session`, HA-D19) and read from Postgres on every request: there is
/// no in-process map or cache, so a restart logs nobody out and a revoke on one replica is seen by every other on its next request.
///
/// `issued_at` and `expires_at` come from the database's own `now()` (the insert's), never the process clock: `"user".status_changed_at`
/// is a Postgres timestamp, and comparing it with a second wall clock could resurrect a stale token or refuse a fresh one under drift.
/// Disable and password-set revocation stay the DB check in `authenticated_principal_with_kind` (`issued_at >= status_changed_at`).
/// Every store error is returned, never turned into "no session": the callers answer `500`, not an accepted session and not a `401`.
#[derive(Default)]
struct SessionStore {}

impl SessionStore {
    /// Mints a token (high-entropy, machine-generated; the same construction `seed-e2e-fixture` uses for its channel credential)
    /// and stores its digest. A DB error, including a (practically impossible) duplicate digest, creates no session.
    async fn issue(&self, pool: &sqlx::PgPool, principal: PrincipalId) -> anyhow::Result<Issued> {
        self.insert_with_ttl(pool, principal, SESSION_TTL).await
    }

    async fn insert_with_ttl(
        &self,
        pool: &sqlx::PgPool,
        principal: PrincipalId,
        ttl: Duration,
    ) -> anyhow::Result<Issued> {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let hash = kubeclaw_store::admin_session::token_hash(&token);
        let secs = i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX);
        let row = kubeclaw_store::admin_session::issue(pool, &hash, principal.0, secs).await?;
        Ok(Issued { token, issued_at: row.issued_at, expires_at: row.expires_at })
    }

    /// Test helper: a token with the given lifetime (whole seconds).
    #[cfg(test)]
    async fn insert(&self, pool: &sqlx::PgPool, principal: PrincipalId, ttl: Duration) -> String {
        self.insert_with_ttl(pool, principal, ttl).await.expect("insert session").token
    }

    /// Deletes the session. Returns whether it was present.
    async fn revoke(&self, pool: &sqlx::PgPool, token: &str) -> Result<bool, sqlx::Error> {
        kubeclaw_store::admin_session::revoke(pool, &kubeclaw_store::admin_session::token_hash(token)).await
    }

    async fn row(
        &self,
        pool: &sqlx::PgPool,
        token: &str,
    ) -> Result<Option<kubeclaw_store::admin_session::SessionRow>, sqlx::Error> {
        kubeclaw_store::admin_session::lookup(pool, &kubeclaw_store::admin_session::token_hash(token)).await
    }

    /// `(issued_at, expires_at)` of a live token.
    async fn times(
        &self,
        pool: &sqlx::PgPool,
        token: &str,
    ) -> Result<Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>, sqlx::Error> {
        Ok(self.row(pool, token).await?.map(|r| (r.issued_at, r.expires_at)))
    }

    async fn lookup(
        &self,
        pool: &sqlx::PgPool,
        token: &str,
    ) -> Result<Option<(PrincipalId, chrono::DateTime<chrono::Utc>)>, sqlx::Error> {
        Ok(self.row(pool, token).await?.map(|r| (PrincipalId(r.principal), r.issued_at)))
    }
}

/// `AdminState`'s namespace when none is configured (`KUBECLAW_JOB_RUNNER=none` leaves `KUBECLAW_NAMESPACE` unset; with no
/// cluster, nothing is spawned or looked up there, so the value only feeds the `workload.namespace` refusal).
pub const DEFAULT_KUBECLAW_NAMESPACE: &str = "kubeclaw";

/// The stream poll of a state built without the wiring's bus (tests): short, since such a state has no connection to wake it.
const DEFAULT_SIGNAL_POLL: Duration = Duration::from_millis(100);

pub struct AdminState {
    pub authenticator: Arc<dyn Authenticator>,
    pub policy: Arc<dyn PolicyEngine>,
    pub pool: sqlx::PgPool,
    pub catalog: Arc<Catalog>,
    /// (W2, review follow-up) The SAME `ConnectionRegistry` the gRPC
    /// `ChannelService` uses -- not a second, independent one. This is what
    /// lets `channel_instance_routes::rotate_channel_instance_credential_route`/
    /// `delete_channel_instance_route` force a live session to end: there is
    /// exactly one registry per coordinator process, and the admin surface
    /// and the channel gRPC service both hold their own `Arc` clone of it.
    pub connections: Arc<ConnectionRegistry>,
    /// T18: the same `KeyRing` the coordinator already loads at startup for
    /// `K8sJobRunner`/`AnthropicProvider` -- the only new field this
    /// milestone adds to `AdminState` (`catalog` and `connections` already
    /// existed, added by the registry milestone). Lets `channel_token_routes::
    /// mint_channel_token_route` mint a `TYP_TUNNEL`/`TYP_BROKER` token
    /// without a second, independently-loaded copy of the broker's signing
    /// key.
    pub keyring: KeyRing,
    /// G5a: the SAME `TurnControl` the channel service and the scheduler use (one registry per
    /// process): `GET/DELETE /admin/turns` read and cancel through it.
    pub turns: Arc<crate::turn::control::TurnControl>,
    sessions: SessionStore,
    /// Brute-force limiter for `POST /v1/session` and the current-password check of `POST /v1/password` (per username and per source IP).
    login_limiter: login_limiter::LoginLimiter,
    /// F1 follow-up (att-f1-brief.md): whole-request timeout, see
    /// `DEFAULT_REQUEST_TIMEOUT`'s doc comment. A state field (not a
    /// baked-in constant) so a test can use a short duration -- `new`
    /// always sets the production default; only `with_request_timeout`
    /// (test-only) changes it.
    pub request_timeout: Duration,
    /// How long `DELETE /admin/conversations/:id` waits for the conversation's turn slot (test hook below).
    pub conversation_busy_wait: Duration,
    /// What `/healthz` reports: the process-global loop registry in production; a test injects its own.
    pub loop_health: crate::supervise::LoopHealth,
    /// `KUBECLAW_RETENTION_CONVERSATION_DAYS` (0 = keep): the deployment default the retention preview applies to instances without an
    /// override (docs/specs/2026-12-01-v2-data-governance.md 6.5, 10).
    pub conversation_retention_days: u32,
    /// The operator ceiling `put_tool_route` warns against (`KUBECLAW_BACKGROUND_JOB_MAX_SECONDS`).
    pub background_max_seconds: u64,
    /// The operator ceiling `put_tool_route` warns `scratch_mib` against (`KUBECLAW_TOOL_SCRATCH_MAX_MIB`).
    pub tool_scratch_max_mib: u32,
    /// The operator ceiling a capability's `tool_timeouts` warn against (`KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`).
    pub capability_tool_timeout_max_seconds: u64,
    /// The ceiling `warm.max_seconds` of a sandbox is validated against (`KUBECLAW_SANDBOX_WARM_MAX_SECONDS`).
    pub sandbox_warm_max_seconds: u64,
    /// The ceiling `warm.max_seconds` of a task-scoped sandbox is validated against (`KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS`).
    pub sandbox_warm_task_max_seconds: u64,
    /// The ceiling a volume class's `size_mib` is validated against (`KUBECLAW_VOLUME_MAX_MIB`).
    pub volume_max_mib: u64,
    /// The job runner, for deleting the warm sandbox pods of an erased conversation or user after its transaction commits. `None`
    /// (tests): the sweep deletes them.
    pub jobs: Option<Arc<dyn crate::jobs::JobRunner>>,
    /// The operator ceiling `put_tool_route` warns `shm_mib` against (`KUBECLAW_TOOL_SHM_MAX_MIB`).
    pub tool_shm_max_mib: u32,
    /// The operator's egress profiles (`KUBECLAW_EGRESS_PROFILES_PATH`); `put_tool_route` warns a bound name
    /// registered with another image. Empty = no warnings. Reloaded on change: routes take one `snapshot` per request.
    pub egress_profiles: crate::egress::EgressProfilesHandle,
    /// The coordinator's own model credentials: the `anthropic` catalog entry and the configured gateway upstream ids
    /// (`KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM`, `KUBECLAW_GATEWAY_CHAT_UPSTREAM`). A tool or capability naming one is warned at PUT
    /// (unmetered use). Empty = no warnings.
    pub llm_credential_ids: Arc<[String]>,
    /// The coordinator's own namespace (`KUBECLAW_NAMESPACE`): a `workload.namespace` equal to it is refused at put
    /// (G6a SD4; the `coordinator`, `broker` and `restricted-dns` ServiceAccounts live there).
    pub kubeclaw_namespace: String,
    /// G6c: reset on a changed PUT, forgotten on DELETE; the GET routes read the TABLE.
    pub health: crate::capability::health::CapabilityHealth,
    /// How `/admin/secrets` reaches a stored secret value. `UnconfiguredSecretWriter` (fails closed) until `with_secrets`.
    pub secret_writer: Arc<dyn crate::secrets::writer::SecretWriter>,
    /// The coordinator's secret-backend view (backend kind, managed Vault area).
    pub secrets: Arc<crate::secrets::SecretsConfig>,
    /// `KUBECLAW_ADMIN_OIDC_AUDIENCE`, when configured: a channel-instance `oidc` override
    /// with this audience is refused at PUT (it would make that channel's tokens admin logins).
    pub admin_oidc_audience: Option<String>,
    /// The normalised install channel OIDC issuer and admin login issuer; an override naming one is refused.
    pub reserved_oidc_issuers: Vec<String>,
    /// The model prices and the deployment's own models (`KUBECLAW_MODEL_PRICES`): the agent profile WARN reads them, and the usage
    /// budget routes' `PUT` guard (`UsageSettings::unpriced_models`). `Default` (no prices, no models) until `with_usage`.
    pub usage: Arc<crate::usage::UsageSettings>,
    /// Longest TTL `POST /admin/channel-tokens` accepts (`KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS`).
    pub channel_token_max_ttl_secs: u64,
    /// Longest life of a delegated-access grant (`KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS`); `None` = no maximum (D12).
    pub access_grant_max_ttl_secs: Option<u64>,
    /// Which install-wide channel verifiers this coordinator has wired (#61). A channel-instance PUT whose manifest needs
    /// a verifier that is absent is refused. A required argument of `new`: there is no default to forget.
    pub channel_verifiers: channel_instance_routes::ChannelVerifiers,
    /// Open `GET /v1/approval-events` streams, capped per process and per principal.
    pub approval_streams: sse::Streams,
    /// Open `GET /v1/activity/events` streams, capped per process and per principal (counted apart from the approvals streams).
    pub activity_streams: sse::Streams,
    /// Open `GET /v1/agent-runs/:id/events` and `GET /v1/tool-calls/:id/events` streams (counted apart from the other families).
    pub run_streams: sse::Streams,
    /// How often a run event stream re-reads its run row (the run's status is observed by polling; docs/specs/2026-12-06-v2-api-consistency.md O10).
    pub run_event_poll: Duration,
    /// Open `GET /admin/audit/authz/export` streams (8 in total, 2 per principal; counted apart from the event streams).
    pub audit_export_streams: audit_export::AuditExportStreams,
    /// The conversations a principal is a roster member of, for the activity API's member level (spec 6.1).
    pub member_source: Arc<dyn crate::activity::access::MemberSource>,
    /// Active mode only (HA R10): the forwarder the activity routes send a per-turn read through to the coordinator that owns the turn.
    /// `None` in single mode, where no activity route ever forwards or reads `turn` rows.
    pub forwarder: Option<Arc<crate::forward::Forwarder>>,
    /// Active mode only (HA R10): fetches the live arguments of an approval another replica holds. `None` in single mode, where the
    /// registry of this process answers alone.
    pub live_peer: Option<Arc<live_peer::LivePeer>>,
    /// How often an approvals stream sends a keepalive and re-checks its credential (spec section 4.5).
    pub approval_keepalive: Duration,
    /// How long `POST /v1/approvals/:id/decision` waits for the gate's acknowledgement before answering 202.
    pub approval_ack_wait: Duration,
    /// The bus the approval and run event streams wake on. A bus without a connection (polls alone) until the wiring sets the real one.
    pub signal_bus: Arc<crate::signal_bus::SignalBus>,
    /// The poll of a stream that has its wake from `signal_bus` (`KUBECLAW_COORDINATOR_SIGNAL_POLL_MS`).
    pub signal_poll: Duration,
    /// This process's token for run stream ids (`run-<epoch>-<n>`); approval stream ids are table ids and carry none.
    pub run_epoch: String,
    /// What an agent profile PUT is checked against: the coordinator model, the allowed models (`KUBECLAW_GATEWAY_ALLOWED_MODELS` plus the routed models) and
    /// `KUBECLAW_MAX_OUTPUT_TOKENS`. A required argument of `new`: there is no default to forget.
    pub agent_limits: AgentLimits,
    /// `KUBECLAW_AGENT_RUN_API`: while false every `/v1/agent-runs` route answers `404 agent_run_api_disabled` (after authentication).
    pub agent_run_api_enabled: bool,
    /// Starts the external API's runs. A `Weak`, so the launcher stays owned by the wiring alone; a dead or absent starter is a 503.
    pub agent_run_api: Option<std::sync::Weak<dyn crate::turn::agent::api::ApiRunStarter>>,
    /// Open `GET /v1/agent-runs/:id?wait=` long-polls, capped per process and per principal.
    pub agent_run_waiters: agent_run_api::AgentRunWaiters,
    /// The run file export service (`None` = exports off): the user and operator export routes read through it.
    pub exports: Option<Arc<crate::export::Exports>>,
}

/// F1 follow-up: whole-request timeout for the admin REST listener
/// (:9002) -- unlike the blob listener, no concurrency cap: admin
/// requests are small, low-rate, and operator-only.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

impl AdminState {
    pub fn new(
        authenticator: Arc<dyn Authenticator>,
        policy: Arc<dyn PolicyEngine>,
        pool: sqlx::PgPool,
        catalog: Arc<Catalog>,
        connections: Arc<ConnectionRegistry>,
        keyring: KeyRing,
        turns: Arc<crate::turn::control::TurnControl>,
        channel_verifiers: channel_instance_routes::ChannelVerifiers,
        agent_limits: AgentLimits,
    ) -> Self {
        Self {
            authenticator,
            policy,
            pool: pool.clone(),
            catalog,
            connections,
            keyring,
            turns,
            sessions: SessionStore::default(),
            login_limiter: login_limiter::LoginLimiter::new(pool.clone()),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            conversation_busy_wait: crate::channel::delete::DEFAULT_BUSY_WAIT,
            loop_health: crate::supervise::LoopHealth::global(),
            background_max_seconds: crate::config::BackgroundConfig::default().max_deadline_seconds,
            tool_scratch_max_mib: crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            capability_tool_timeout_max_seconds: 120,
            sandbox_warm_max_seconds: crate::config::DEFAULT_SANDBOX_WARM_MAX_SECONDS,
            sandbox_warm_task_max_seconds: crate::config::DEFAULT_SANDBOX_WARM_TASK_MAX_SECONDS,
            volume_max_mib: crate::config::DEFAULT_VOLUME_MAX_MIB,
            conversation_retention_days: 0,
            jobs: None,
            tool_shm_max_mib: crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            egress_profiles: Default::default(),
            llm_credential_ids: Arc::from(Vec::<String>::new()),
            kubeclaw_namespace: DEFAULT_KUBECLAW_NAMESPACE.to_string(),
            health: crate::capability::health::CapabilityHealth::disabled(),
            secret_writer: Arc::new(crate::secrets::writer::UnconfiguredSecretWriter),
            secrets: Arc::new(crate::secrets::SecretsConfig::default()),
            admin_oidc_audience: None,
            reserved_oidc_issuers: Vec::new(),
            usage: Default::default(),
            channel_token_max_ttl_secs: crate::config::DEFAULT_CHANNEL_TOKEN_MAX_TTL_SECS,
            access_grant_max_ttl_secs: None,
            channel_verifiers,
            approval_streams: sse::Streams::default(),
            activity_streams: sse::Streams::default(),
            run_streams: sse::Streams::default(),
            run_event_poll: run_events::POLL,
            audit_export_streams: audit_export::AuditExportStreams::default(),
            member_source: Arc::new(crate::activity::access::NoMembers),
            forwarder: None,
            live_peer: None,
            approval_keepalive: sse::KEEPALIVE,
            approval_ack_wait: approval_api::ACK_WAIT,
            signal_bus: crate::signal_bus::SignalBus::new(),
            signal_poll: DEFAULT_SIGNAL_POLL,
            run_epoch: format!("{:016x}", rand::random::<u64>()),
            agent_limits,
            agent_run_api_enabled: false,
            agent_run_api: None,
            agent_run_waiters: agent_run_api::AgentRunWaiters::default(),
            exports: None,
        }
    }

    /// The run file export service the export routes read through (`None` keeps exports off).
    pub fn with_exports(mut self, exports: Option<Arc<crate::export::Exports>>) -> Self {
        self.exports = exports;
        self
    }

    /// The external agent-run API's starter (a `Weak`: the wiring keeps the only strong reference).
    pub fn with_agent_run_api(mut self, starter: std::sync::Weak<dyn crate::turn::agent::api::ApiRunStarter>) -> Self {
        self.agent_run_api = Some(starter);
        self
    }

    /// `KUBECLAW_AGENT_RUN_API`: turns the `/v1/agent-runs` routes on (default off).
    pub fn with_agent_run_api_enabled(mut self, enabled: bool) -> Self {
        self.agent_run_api_enabled = enabled;
        self
    }

    /// Test-only: replaces the long-poll caps (production: 64 per process, 4 per principal).
    pub fn with_agent_run_waiter_caps(mut self, global: usize, per_principal: usize) -> Self {
        self.agent_run_waiters = agent_run_api::AgentRunWaiters::with_caps(global, per_principal);
        self
    }

    /// Test-only: shortens the approvals stream keepalive (and so its credential re-check interval).
    pub fn with_approval_keepalive(mut self, d: Duration) -> Self {
        self.approval_keepalive = d;
        self
    }

    /// Active mode: the forwarder activity detail and per-turn streams are sent through (`None` keeps every activity route local).
    pub fn with_forwarder(mut self, forwarder: Option<Arc<crate::forward::Forwarder>>) -> Self {
        self.forwarder = forwarder;
        self
    }

    /// Active mode: the forwarder and the live peer of this process together (`None` is single mode).
    pub fn with_peers(
        mut self,
        peers: Option<(Arc<crate::forward::Forwarder>, Arc<live_peer::LivePeer>)>,
    ) -> Self {
        let (forwarder, live_peer) = peers.unzip();
        self.forwarder = forwarder;
        self.live_peer = live_peer;
        self
    }

    /// Active mode: where the live arguments of an approval another replica holds are fetched from (`None` keeps the local registry alone).
    pub fn with_live_peer(mut self, live_peer: Option<Arc<live_peer::LivePeer>>) -> Self {
        self.live_peer = live_peer;
        self
    }

    /// Test-only: shortens the decision acknowledgement wait.
    pub fn with_approval_ack_wait(mut self, d: Duration) -> Self {
        self.approval_ack_wait = d;
        self
    }

    /// Test-only: replaces the approvals stream caps (production: 64 per process, 4 per principal).
    pub fn with_approval_stream_caps(mut self, global: usize, per_principal: usize) -> Self {
        self.approval_streams = sse::Streams::with_caps(global, per_principal);
        self
    }

    /// Test-only: replaces the activity stream caps (production: 64 per process, 4 per principal).
    pub fn with_activity_stream_caps(mut self, global: usize, per_principal: usize) -> Self {
        self.activity_streams = sse::Streams::with_caps(global, per_principal);
        self
    }

    /// Test-only: replaces the run event stream caps (production: 64 per process, 4 per principal).
    pub fn with_run_stream_caps(mut self, global: usize, per_principal: usize) -> Self {
        self.run_streams = sse::Streams::with_caps(global, per_principal);
        self
    }

    /// The bus and poll the approval and run event streams wake on (the wiring's; a fresh state has a bus with no connection).
    pub fn with_signal_bus(mut self, bus: Arc<crate::signal_bus::SignalBus>, poll: Duration) -> Self {
        self.signal_bus = bus;
        self.signal_poll = poll;
        self
    }

    /// Test-only: the interval at which a run event stream re-reads its run (production: 500 ms).
    pub fn with_run_event_poll(mut self, d: Duration) -> Self {
        self.run_event_poll = d;
        self
    }

    /// Test-only: replaces the audit export caps (production: 8 per process, 2 per principal).
    pub fn with_audit_export_caps(mut self, global: usize, per_principal: usize) -> Self {
        self.audit_export_streams = audit_export::AuditExportStreams::with_caps(global, per_principal);
        self
    }

    /// Test-only: the audit export caps and the time a batch may wait for a client that is not reading (production: 60 s).
    pub fn with_audit_export_limits(mut self, global: usize, per_principal: usize, send_timeout: Duration) -> Self {
        self.audit_export_streams = audit_export::AuditExportStreams::with_limits(global, per_principal, send_timeout);
        self
    }

    /// Test-only: the audit export producer panics before batch `n` (0 = before the first); the body must end with an error.
    pub fn with_audit_export_panic_before_batch(mut self, n: usize) -> Self {
        self.audit_export_streams = self.audit_export_streams.with_panic_before_batch(n);
        self
    }

    /// The roster source of the activity API's member level (the default knows no members).
    pub fn with_member_source(mut self, source: Arc<dyn crate::activity::access::MemberSource>) -> Self {
        self.member_source = source;
        self
    }

    /// The usage settings (production: the one `main` builds for the turn loop and the gateway).
    pub fn with_usage(mut self, usage: Arc<crate::usage::UsageSettings>) -> Self {
        self.usage = usage;
        self
    }

    /// The reserved OIDC issuers (see the field's doc).
    pub fn with_reserved_oidc_issuers(mut self, issuers: Vec<String>) -> Self {
        self.reserved_oidc_issuers = issuers;
        self
    }

    /// The configured admin OIDC audience (see the field's doc).
    pub fn with_admin_oidc_audience(mut self, audience: Option<String>) -> Self {
        self.admin_oidc_audience = audience;
        self
    }

    /// Sets the longest life of a delegated-access grant (`main` passes `KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS`).
    pub fn with_access_grant_max_ttl_secs(mut self, secs: Option<u64>) -> Self {
        self.access_grant_max_ttl_secs = secs;
        self
    }

    /// Sets the longest TTL a channel token may be minted with (`main` passes the configured value).
    pub fn with_channel_token_max_ttl_secs(mut self, secs: u64) -> Self {
        self.channel_token_max_ttl_secs = secs;
        self
    }

    /// G6c: the live capability health handle (`main` passes the one the turn loop and the prober share).
    pub fn with_health(mut self, health: crate::capability::health::CapabilityHealth) -> Self {
        self.health = health;
        self
    }

    /// Installs the broker-backed writer and the backend view (`main`), or a fake writer (tests).
    pub fn with_secrets(
        mut self,
        writer: Arc<dyn crate::secrets::writer::SecretWriter>,
        config: Arc<crate::secrets::SecretsConfig>,
    ) -> Self {
        self.secret_writer = writer;
        self.secrets = config;
        self
    }

    /// Sets the namespace `put_capability_route` refuses for `workload.namespace` (`main` passes `config.namespace`).
    pub fn with_kubeclaw_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.kubeclaw_namespace = namespace.into();
        self
    }

    /// The operator ceiling `put_tool_route` warns against (`KUBECLAW_BACKGROUND_JOB_MAX_SECONDS`).
    pub fn with_background_max_seconds(mut self, seconds: u64) -> Self {
        self.background_max_seconds = seconds;
        self
    }

    /// The job runner erase routes delete warm sandbox pods with.
    pub fn with_jobs(mut self, jobs: Arc<dyn crate::jobs::JobRunner>) -> Self {
        self.jobs = Some(jobs);
        self
    }

    /// The ceiling `warm.max_seconds` is validated against (`KUBECLAW_SANDBOX_WARM_MAX_SECONDS`).
    pub fn with_sandbox_warm_max_seconds(mut self, seconds: u64) -> Self {
        self.sandbox_warm_max_seconds = seconds;
        self
    }

    /// The ceiling `warm.max_seconds` of a task-scoped sandbox is validated against (`KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS`).
    pub fn with_sandbox_warm_task_max_seconds(mut self, seconds: u64) -> Self {
        self.sandbox_warm_task_max_seconds = seconds;
        self
    }

    /// The ceiling a volume class's `size_mib` is validated against (`KUBECLAW_VOLUME_MAX_MIB`).
    pub fn with_volume_max_mib(mut self, mib: u64) -> Self {
        self.volume_max_mib = mib;
        self
    }

    /// The operator ceiling `put_tool_route` warns `scratch_mib` against (`KUBECLAW_TOOL_SCRATCH_MAX_MIB`).
    pub fn with_tool_scratch_max_mib(mut self, mib: u32) -> Self {
        self.tool_scratch_max_mib = mib;
        self
    }

    /// The operator ceiling a capability's `tool_timeouts` warn against (`KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`).
    pub fn with_capability_tool_timeout_max_seconds(mut self, secs: u64) -> Self {
        self.capability_tool_timeout_max_seconds = secs;
        self
    }

    /// The operator ceiling `put_tool_route` warns `shm_mib` against (`KUBECLAW_TOOL_SHM_MAX_MIB`).
    pub fn with_tool_shm_max_mib(mut self, mib: u32) -> Self {
        self.tool_shm_max_mib = mib;
        self
    }

    /// The loaded profiles file `put_tool_route` warns against.
    pub fn with_egress_profiles(mut self, profiles: impl Into<crate::egress::EgressProfilesHandle>) -> Self {
        self.egress_profiles = profiles.into();
        self
    }

    /// The credential ids `put_tool_route` and `put_capability_route` warn about (the coordinator's model credentials).
    pub fn with_llm_credential_ids(mut self, ids: Vec<String>) -> Self {
        self.llm_credential_ids = ids.into();
        self
    }

    /// Test-only override -- production always constructs via `new` and
    /// keeps `DEFAULT_REQUEST_TIMEOUT`.
    pub fn with_request_timeout(mut self, request_timeout: Duration) -> Self {
        self.request_timeout = request_timeout;
        self
    }

    /// The deployment's `KUBECLAW_RETENTION_CONVERSATION_DAYS` for the retention preview.
    pub fn with_conversation_retention_days(mut self, days: u32) -> Self {
        self.conversation_retention_days = days;
        self
    }

    /// Test seam: the loop-health view `/healthz` answers from.
    pub fn with_loop_health(mut self, health: crate::supervise::LoopHealth) -> Self {
        self.loop_health = health;
        self
    }

    /// Test-only override of the conversation-delete slot wait.
    pub fn with_conversation_busy_wait(mut self, d: Duration) -> Self {
        self.conversation_busy_wait = d;
        self
    }
}

/// The long-lived event stream routes, merged outside the request timeout.
fn stream_routes() -> AdminRoutes {
    approval_api::stream_routes()
        .merge(activity_api::stream_routes())
        .merge(delegated_approvals::stream_routes())
        .merge(delegated_activity::stream_routes())
        .merge(run_events::stream_routes())
        .merge(audit_export::stream_routes())
        .merge(export_routes::stream_routes())
}

/// The specs of every route the admin listener serves (needs no state).
pub fn route_table() -> Vec<access::RouteSpec> {
    let mut specs = router_routes().finish().1;
    specs.extend(stream_routes().finish().1);
    specs
}

pub fn router(state: Arc<AdminState>) -> Router {
    let request_timeout = state.request_timeout;
    let health = state.loop_health.clone();
    let table = access::AccessTable::new(&route_table());
    let enforce_state = access::EnforceState { state: state.clone(), table };
    let layer = || axum::middleware::from_fn_with_state(enforce_state.clone(), access::enforce);
    // The event stream is long-lived by design, so it is merged outside the whole-request timeout.
    let streams = stream_routes().finish().0.route_layer(layer()).with_state(state.clone());
    let app = router_routes()
        .finish()
        .0
        .route_layer(layer())
        .layer(axum::middleware::from_fn_with_state(
            request_timeout,
            envelope::timeout_layer,
        ))
        .with_state(state)
        .merge(streams)
        .merge(crate::net::healthz_router(health))
        // The net under every handler: no non-2xx answer leaves the listener without the JSON envelope (`envelope.rs`).
        .layer(axum::middleware::from_fn(envelope::seal));
    // Tests and the `test-hooks` feature only: every exchange is validated against the route's OpenAPI declaration (`openapi/check.rs`).
    #[cfg(any(test, feature = "test-hooks"))]
    let app = app.layer(axum::middleware::from_fn(openapi::check::layer));
    app
}

/// Any valid credential and nothing else (`DELETE`/`GET /v1/session`, `GET /v1/audit`).
const AUTHED: Access = Access::Authenticated { handler_enforced: None };

/// The main (request-timeout-bounded) routes: the admin REST surface plus the approvals and activity list/get routes.
fn router_routes() -> AdminRoutes {
    AdminRoutes::new()
        .merge(session_routes::routes())
        .merge(openapi::routes())
        .get("/admin/users", list_users, Access::read("admin:users"))
        .post("/admin/users", user_routes::create_user_route, Access::admin("admin:users"))
        .get("/admin/users/:username", user_routes::get_user_route, Access::read("admin:users"))
        .post("/admin/users/:username/password", user_routes::set_password_route, Access::admin("admin:users"))
        .post("/admin/users/:username/disable", user_routes::disable_user_route, Access::admin("admin:users"))
        .post("/admin/users/:username/erase", user_routes::erase_user_route, Access::admin("admin:users"))
        .post("/admin/users/:username/enable", user_routes::enable_user_route, Access::admin("admin:users"))
        .post("/admin/users/:username/approve", user_routes::approve_user_route, Access::admin("admin:users"))
        .put("/admin/users/:username/integration", user_routes::set_integration_route, Access::admin("admin:users"))
        .merge(api_key_routes::own_routes())
        .get("/admin/users/:username/api-keys", api_key_routes::list_api_keys_route, Access::read("admin:users"))
        .post("/admin/users/:username/api-keys", api_key_routes::create_api_key_route, Access::admin("admin:users"))
        .delete("/admin/users/:username/api-keys", api_key_routes::revoke_all_api_keys_route, Access::admin("admin:users"))
        .get("/admin/users/:username/api-keys/:id", api_key_routes::get_api_key_route, Access::read("admin:users"))
        .delete("/admin/users/:username/api-keys/:id", api_key_routes::revoke_api_key_route, Access::admin("admin:users"))
        .get("/admin/registration", registration_routes::get_registration_route, Access::read("admin:registration"))
        .put("/admin/registration", registration_routes::put_registration_route, Access::admin("admin:registration"))
        .merge(approval_api::routes())
        .merge(notice_grant_routes::routes())
        .merge(export_routes::routes())
        .merge(agent_run_api::routes())
        .merge(tool_call_api::routes())
        .merge(discovery_routes::routes())
        .merge(permissions_routes::routes())
        .merge(watchers_routes::routes())
        .merge(run_events::routes())
        .merge(activity_api::routes())
        .merge(access_grant_routes::routes())
        .merge(delegated_api::routes())
        .merge(delegated_approvals::routes())
        .merge(delegated_activity::routes())
        .merge(delegated_runs::routes())
        .merge(delegated_audit::routes())
        .get("/admin/identities", identity_routes::list_identities_route, Access::read("admin:users"))
        .post("/admin/identities", link_identity_route, Access::admin("admin:users"))
        .get("/admin/identities/:provider/:subject", identity_routes::get_identity_route, Access::read("admin:users"))
        .delete("/admin/identities/:provider/:subject", unlink_identity_route, Access::admin("admin:users"))
        .post("/admin/identity-relinks/clear", identity_routes::clear_relink_route, Access::admin("admin:users"))
        .get("/admin/registry/tools", registry_routes::list_tools_route, Access::read("admin:tools"))
        .put("/admin/registry/tools/:name", registry_routes::put_tool_route, Access::admin("admin:tools"))
        .get("/admin/registry/tools/:name", registry_routes::get_tool_route, Access::read("admin:tools"))
        .delete("/admin/registry/tools/:name", registry_routes::delete_tool_route, Access::admin("admin:tools"))
        .get("/admin/sandboxes", sandbox_routes::list_sandboxes_route, Access::read("admin:sandboxes"))
        .put("/admin/sandboxes/:name", sandbox_routes::put_sandbox_route, Access::admin("admin:sandboxes"))
        .get("/admin/sandboxes/:name", sandbox_routes::get_sandbox_route, Access::read("admin:sandboxes"))
        .delete("/admin/sandboxes/:name", sandbox_routes::delete_sandbox_route, Access::admin("admin:sandboxes"))
        .get("/admin/tool-output-rules", tool_output_rule_routes::list_rules_route, Access::read("admin:tool_output_rules"))
        .put("/admin/tool-output-rules/:name", tool_output_rule_routes::put_rule_route, Access::admin("admin:tool_output_rules"))
        .get("/admin/tool-output-rules/:name", tool_output_rule_routes::get_rule_route, Access::read("admin:tool_output_rules"))
        .delete("/admin/tool-output-rules/:name", tool_output_rule_routes::delete_rule_route, Access::admin("admin:tool_output_rules"))
        .get("/admin/volumes", volume_routes::list_volumes_route, Access::read("admin:volumes"))
        .get("/admin/volume-orphans", volume_routes::list_orphans_route, Access::read("admin:volumes"))
        .post("/admin/volume-orphans/release", volume_routes::release_orphans_route, Access::admin("admin:volumes"))
        .put("/admin/volumes/:name", volume_routes::put_volume_route, Access::admin("admin:volumes"))
        .get("/admin/volumes/:name", volume_routes::get_volume_route, Access::read("admin:volumes"))
        .delete("/admin/volumes/:name", volume_routes::delete_volume_route, Access::admin("admin:volumes"))
        .get("/admin/volumes/:name/instances", volume_routes::list_instances_route, Access::read("admin:volumes"))
        .delete("/admin/volumes/:name/instances", volume_routes::delete_instances_route, Access::admin("admin:volumes"))
        .delete("/admin/volumes/:name/instances/:id", volume_routes::delete_instance_route, Access::admin("admin:volumes"))
        .get("/admin/registry/capabilities", registry_routes::list_capabilities_route, Access::read("admin:capabilities"))
        .put("/admin/registry/capabilities/:name", registry_routes::put_capability_route, Access::admin("admin:capabilities"))
        .get("/admin/registry/capabilities/:name", registry_routes::get_capability_route, Access::read("admin:capabilities"))
        .delete("/admin/registry/capabilities/:name", registry_routes::delete_capability_route, Access::admin("admin:capabilities"))
        .get("/admin/registry/capabilities/:name/tools", tool_surface_routes::get_capability_tools_route, Access::read("admin:capabilities"))
        .get("/admin/registry/channels", registry_routes::list_channels_route, Access::read("admin:channels"))
        .put("/admin/registry/channels/:name", registry_routes::put_channel_route, Access::admin("admin:channels"))
        .get("/admin/registry/channels/:name", registry_routes::get_channel_route, Access::read("admin:channels"))
        .delete("/admin/registry/channels/:name", registry_routes::delete_channel_route, Access::admin("admin:channels"))
        .get("/admin/channel-instances", channel_instance_routes::list_channel_instances_route, Access::read("admin:channel_instances"))
        .put("/admin/channel-instances/:id", channel_instance_routes::put_channel_instance_route, Access::admin("admin:channel_instances"))
        .get("/admin/channel-instances/:id", channel_instance_routes::get_channel_instance_route, Access::read("admin:channel_instances"))
        .delete("/admin/channel-instances/:id", channel_instance_routes::delete_channel_instance_route, Access::admin("admin:channel_instances"))
        .post("/admin/channel-instances/:id/credential", channel_instance_routes::rotate_channel_instance_credential_route, Access::admin("admin:channel_instances"))
        .get("/admin/roles", role_routes::list_roles_route, Access::read("admin:roles"))
        .put("/admin/roles/:name", role_routes::put_role_route, Access::admin("admin:roles"))
        .get("/admin/roles/:name", role_routes::get_role_route, Access::read("admin:roles"))
        .delete("/admin/roles/:name", role_routes::delete_role_route, Access::admin("admin:roles"))
        .post("/admin/bindings", binding_routes::create_binding_route, Access::admin("admin:roles"))
        .get("/admin/bindings", binding_routes::list_bindings_route, Access::read("admin:roles"))
        .get("/admin/bindings/:role/:subject_kind/:subject", binding_routes::get_binding_route, Access::read("admin:roles"))
        .delete("/admin/bindings/:role/:subject_kind/:subject", binding_routes::delete_binding_route, Access::admin("admin:roles"))
        .post("/admin/channel-tokens", channel_token_routes::mint_channel_token_route, Access::admin("admin:channel_tokens"))
        .post("/admin/registry/capabilities/:name/service-token", service_token_routes::mint_service_token_route, Access::admin("admin:capabilities"))
        .post("/admin/registry/capabilities/:name/service-token/rotate", service_token_routes::rotate_service_token_route, Access::admin("admin:capabilities"))
        .put("/admin/quota", quota_routes::put_quota_route, Access::admin("admin:quota"))
        .get("/admin/quota", quota_routes::list_quota_route, Access::read("admin:quota"))
        .get("/admin/quota/:subject_kind/:subject/:kind", quota_routes::get_quota_route, Access::read("admin:quota"))
        .delete("/admin/quota/:subject_kind/:subject/:kind", quota_routes::delete_quota_route, Access::admin("admin:quota"))
        .put("/admin/usage/budgets", usage_routes::put_budget_route, Access::admin("admin:usage"))
        .get("/admin/usage/budgets", usage_routes::list_budgets_route, Access::read("admin:usage"))
        .get("/admin/usage/budgets/:subject_kind/:subject/:metric/:period", usage_routes::get_budget_route, Access::read("admin:usage"))
        .delete("/admin/usage/budgets/:subject_kind/:subject/:metric/:period", usage_routes::delete_budget_route, Access::admin("admin:usage"))
        .get("/admin/usage", usage_routes::report_route, Access::read("admin:usage"))
        .get("/admin/usage/calls", usage_routes::calls_route, Access::read("admin:usage"))
        .get("/admin/secrets", secret_routes::list_secrets_route, Access::read("admin:secrets"))
        .post("/admin/secrets", secret_routes::register_secret_route, Access::admin("admin:secrets"))
        .get("/admin/secrets/:name", secret_routes::get_secret_route, Access::read("admin:secrets"))
        .put("/admin/secrets/:name", secret_routes::put_secret_route, Access::admin("admin:secrets"))
        .delete("/admin/secrets/:name", secret_routes::delete_secret_route, Access::admin("admin:secrets"))
        .get("/admin/services", service_routes::list_services_route, Access::read("admin:services"))
        .post("/admin/services", service_routes::create_service_route, Access::admin("admin:services"))
        .get("/admin/services/:id", service_routes::get_service_route, Access::read("admin:services"))
        .delete("/admin/services/:id", service_routes::delete_service_route, Access::admin("admin:services"))
        .post("/admin/services/:id/approve", service_routes::approve_service_route, Access::admin("admin:services"))
        .post("/admin/services/:id/reject", service_routes::reject_service_route, Access::admin("admin:services"))
        .post("/admin/services/:id/disable", service_routes::disable_service_route, Access::admin("admin:services"))
        .get("/admin/schedules", schedule_routes::list_schedules_route, Access::read("admin:schedules"))
        .get("/admin/schedules/:id", schedule_routes::get_schedule_route, Access::read("admin:schedules"))
        .post("/admin/schedules/:id/cancel", schedule_routes::cancel_schedule_route, Access::admin("admin:schedules"))
        .get("/admin/conversations", conversation_routes::list_conversations_route, Access::read("admin:conversations"))
        .get("/admin/conversations/:id", conversation_routes::get_conversation_route, Access::read("admin:conversations"))
        .delete("/admin/conversations/:id", conversation_routes::delete_conversation_route, Access::admin("admin:conversations"))
        .put("/admin/conversations/:id/owner", conversation_routes::set_conversation_owner_route, Access::admin("admin:conversations"))
        .put("/admin/conversations/:id/hold", conversation_routes::set_conversation_hold_route, Access::admin("admin:conversations"))
        .get("/admin/retention/conversations/preview", retention_routes::preview_conversations_route, Access::read("admin:conversations"))
        .get("/admin/agent-profiles", agent_routes::list_agent_profiles_route, Access::read("admin:agent_profiles"))
        .put("/admin/agent-profiles/:name", agent_routes::put_agent_profile_route, Access::admin("admin:agent_profiles"))
        .get("/admin/agent-profiles/:name", agent_routes::get_agent_profile_route, Access::read("admin:agent_profiles"))
        .delete("/admin/agent-profiles/:name", agent_routes::delete_agent_profile_route, Access::admin("admin:agent_profiles"))
        .get("/admin/agent-runs", agent_routes::list_agent_runs_route, Access::read("admin:agent_runs"))
        .get("/admin/agent-runs/:id", agent_routes::get_agent_run_route, Access::read("admin:agent_runs"))
        .post("/admin/agent-runs/:id/cancel", agent_routes::cancel_agent_run_route, Access::admin("admin:agent_runs"))
        .get("/admin/approvals", approval_routes::list_approvals_route, Access::read("admin:approvals"))
        .get("/admin/approvals/:id", approval_routes::get_approval_route, Access::read("admin:approvals"))
        .post("/admin/approvals/:id/deny", approval_routes::deny_approval_route, Access::admin("admin:approvals"))
        .get("/admin/tasks", task_routes::list_tasks_route, Access::read("admin:tasks"))
        .get("/admin/tasks/:id", task_routes::get_task_route, Access::read("admin:tasks"))
        .get("/admin/tasks/:id/tree", task_routes::task_tree_route, Access::read("admin:tasks"))
        .post("/admin/tasks/:id/cancel", task_routes::cancel_task_route, Access::admin("admin:tasks"))
        .get("/admin/turns", turn_routes::list_turns_route, Access::read("admin:turns"))
        .get("/admin/turns/:turn_id", turn_routes::get_turn_route, Access::read("admin:turns"))
        .post("/admin/turns/:turn_id/cancel", turn_routes::cancel_turn_route, Access::admin("admin:turns"))
        .get("/admin/groups", group_routes::list_groups_route, Access::read("admin:groups"))
        .post("/admin/groups", group_routes::create_group_route, Access::admin("admin:groups"))
        .get("/admin/groups/:name", group_routes::get_group_route, Access::read("admin:groups"))
        .delete("/admin/groups/:name", group_routes::delete_group_route, Access::admin("admin:groups"))
        .get("/admin/groups/:name/members", group_routes::list_group_members_route, Access::read("admin:groups"))
        .put("/admin/groups/:name/members/:username", group_routes::add_group_member_route, Access::admin("admin:groups"))
        .delete("/admin/groups/:name/members/:username", group_routes::remove_group_member_route, Access::admin("admin:groups"))
        .get("/admin/audit/authz", audit_routes::list_authz_audit_route, Access::read("admin:audit"))
        .get("/admin/egress-events", egress_routes::list_egress_events_route, Access::read("admin:audit"))
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

/// What authenticated a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Credential {
    Session,
    /// A `kcak_` key, with its `approvals` flag. `scope_of` is `Some(key id)` for a tool-call key (a key with a tool scope): such a key
    /// authenticates only the `/v1/tool-calls` routes (`access::enforce`), and the start handler reads the scope by this id.
    /// `key_id` is the key's own id (recorded on the runs and tool calls it starts).
    ApiKey { approvals: bool, key_id: Uuid, scope_of: Option<Uuid> },
}

/// Authenticates the request, saying which kind of credential it was.
pub(crate) async fn authenticated_principal_with_kind(
    state: &AdminState,
    headers: &HeaderMap,
) -> Result<(PrincipalId, Credential), AdminError> {
    let token = bearer_token(headers).ok_or_else(AdminError::unauthorized)?;
    // An admin API key never touches the session store: branch on the prefix.
    if token.starts_with(kubeclaw_store::api_key::KEY_PREFIX) {
        return match kubeclaw_store::api_key::authenticate_key(&state.pool, token).await {
            Ok(Some(k)) => Ok((
                PrincipalId(k.user_id),
                Credential::ApiKey {
                    approvals: k.approvals,
                    key_id: k.key_id,
                    scope_of: k.scoped.then_some(k.key_id),
                },
            )),
            Ok(None) => Err(AdminError::unauthorized()),
            Err(_) => Err(AdminError::internal()),
        };
    }
    let (principal, issued_at) = state
        .sessions
        .lookup(&state.pool, token)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(AdminError::unauthorized)?;

    // S3-T4: a session issued before its principal was disabled must stop
    // working immediately, not merely lose every grant on the next
    // `authorize()` call -- checked here, on every lookup, rather than by
    // sweeping `SessionStore` on disable (smaller, and race-free: there is
    // no window where a session outlives its principal's disable by more
    // than this one query).
    //
    // (fix round 2) A bare status check alone is a GATE, not a REVOCATION:
    // it stops a disabled principal's session immediately, but does
    // nothing to a session that was live BEFORE the disable once the same
    // principal is later re-enabled -- the token would silently start
    // working again with zero further action from whoever holds it. The
    // `issued_at < status_changed_at` half closes that: `status_changed_at`
    // moves forward on every disable AND every enable
    // (`rbac::set_user_status`), so a token issued before the most recent
    // transition (of either kind) is refused, and a token issued at or
    // after it (a fresh login post-enable) is not. `Some((false, _))`
    // (disabled), `Some((true, changed_at))` with a stale `issued_at`, and
    // `None` (the row is gone) all refuse identically -- no distinguishing
    // detail on the wire. The second value is the later of
    // `status_changed_at` and `password_changed_at`, so a password set ends
    // earlier sessions the same way (docs/reviews/2026-12-06-rbac-review-triage.md F4).
    let row: Option<(bool, chrono::DateTime<chrono::Utc>)> =
        kubeclaw_store::rbac::user_session_state(&state.pool, principal.0)
            .await
            .map_err(|_| AdminError::internal())?;
    match row {
        Some((true, status_changed_at)) if issued_at >= status_changed_at => {
            Ok((principal, Credential::Session))
        }
        _ => Err(AdminError::unauthorized()),
    }
}

/// The one authorization check every `admin:*` endpoint shares: ceiling RBAC
/// (architecture §4.1/§4.3), `verb` on the endpoint's own resource string
/// (`Verb::Read` for GET/list handlers, `Verb::Admin` for mutations; the
/// policy engine lets `Admin` satisfy `Read`), `channel: None` since an admin API call has no channel context
/// to ceiling it against. Not a new mechanism -- the same `PolicyEngine`
/// every tool/capability invocation already goes through.
async fn require_admin_grant(
    policy: &dyn PolicyEngine,
    principal: PrincipalId,
    resource: &str,
    verb: Verb,
) -> Result<(), AdminError> {
    // The access check of an operator action: the engine must audit (never a non-auditing dry-run view).
    kubeclaw_policy::require_auditing(policy).map_err(|_| AdminError::internal())?;
    let decision = policy
        .authorize(&AuthzRequest {
            principal,
            verb,
            resource: ResourceRef(resource.to_string()),
            channel: None,
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .map_err(|_| AdminError::internal())?;
    match decision {
        Decision::Allow => Ok(()),
        Decision::Deny { .. } => Err(AdminError::forbidden(resource, verb)),
    }
}

/// Unknown parameters are rejected (400 `invalid_query`): a typo like `?staus=pending` must not return the unfiltered list.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListUsersQuery {
    limit: Option<u32>,
    cursor: Option<String>,
    status: Option<String>,
    since: Option<String>,
    until: Option<String>,
}
strict_page!(ListUsersQuery);

async fn list_users(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ListUsersQuery>,
) -> Result<Json<pagination::Page<user_routes::UserSummary>>, AdminError> {
    let page = q.page().resolve()?;
    let after = pagination::exactly::<1>(&page.after)?.map(|a| a[0].clone());
    // A filter that cannot be understood is a 400, never an unfiltered list.
    let status = match q.status.as_deref() {
        None => None,
        Some(s @ ("active" | "disabled" | "pending")) => Some(s.to_string()),
        Some(_) => {
            return Err(AdminError::bad_request(
                "invalid_status",
                "status must be one of active, disabled, pending",
            )
            .with_field("status"))
        }
    };
    let since = timefmt::instant_param("since", q.since.as_deref())?;
    let until = timefmt::instant_param("until", q.until.as_deref())?;

    // `created_at` is NULL for pre-upgrade rows, which a `since`/`until` window excludes.
    let rows: Vec<user_routes::UserRow> =
        kubeclaw_store::rbac::list_users_page(&state.pool, after, page.limit + 1, status, since, until)
            .await
    .map_err(|_| AdminError::internal())?;

    let rows = rows
        .into_iter()
        .map(user_routes::UserSummary::from_row)
        .collect();
    Ok(Json(pagination::Page::from_probe(rows, page.limit, |u| {
        vec![u.username.clone()]
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkIdentityRequest {
    provider: String,
    subject: String,
    username: String,
    /// G7: the sender's current key fingerprint; pinned so a later change is caught.
    #[serde(default)]
    fingerprint: Option<String>,
}

/// `true` iff `e` is one of `link_identity`/`unlink_identity`'s two
/// request-validation errors (`InvalidProvider`, `EmptyField`) -- the admin
/// supplied something malformed, not something that failed on the server's
/// own account. Shared by both handlers so the 400 mapping only exists once.
fn is_bad_request(e: &anyhow::Error) -> bool {
    e.downcast_ref::<identity::InvalidProvider>().is_some()
        || e.downcast_ref::<identity::EmptyField>().is_some()
        || e.downcast_ref::<identity::InvalidFingerprint>().is_some()
}

/// The 400 for an identity the store refused: fixed text, `field` the input at fault.
fn invalid_identity(e: &anyhow::Error) -> AdminError {
    let field = if e.downcast_ref::<identity::InvalidProvider>().is_some() {
        "provider"
    } else if e.downcast_ref::<identity::InvalidFingerprint>().is_some() {
        "fingerprint"
    } else {
        e.downcast_ref::<identity::EmptyField>().map_or("subject", |f| f.0)
    };
    AdminError::bad_request("invalid_identity", "the identity input is not valid").with_field(field)
}

/// `POST /admin/identities` (spec M15). Thin wiring over
/// `kubeclaw_store::identity::link_identity` -- that function is the
/// create-only property's (and the `channel:`-only scoping's) only
/// implementation; this handler adds nothing but the authn/authz gate, the
/// outcome-to-status mapping, and the audit log line.
async fn link_identity_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(req): StrictJson<LinkIdentityRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), AdminError> {
    // A10: target-user escalation guard. Resolve the target user (if any --
    // an unknown username is left to identity::link_identity's own
    // UnknownUsername -> 404 mapping below, unchanged) BEFORE linking:
    // linking your own channel identity to a user you do not dominate is
    // exactly the impersonation path A10 exists to close.
    let target_id: Option<Uuid> =
        kubeclaw_store::rbac::user_id_by_username(&state.pool, &req.username)
            .await
            .map_err(|_| AdminError::internal())?;
    if let Some(target_id) = target_id {
        let actor_grants = state
            .policy
            .effective_grants(principal)
            .await
            .map_err(|_| AdminError::internal())?;
        let target_grants = escalation::user_reach(&state, PrincipalId(target_id))
            .await
            .map_err(|_| AdminError::internal())?;
        if let Some(err) = escalation::not_dominated(&actor_grants, &target_grants) {
            escalation::log_refusal(&state.pool, principal, "user", &req.username, "link_identity", &err).await;
            return Err(AdminError::forbidden_because(
                "escalation_refused",
                err.to_string(),
            ));
        }
    }

    match identity::link_identity_pinned_as(
        &state.pool,
        &req.provider,
        &req.subject,
        &req.username,
        req.fingerprint.as_deref(),
        Some(principal.0),
    )
    .await
    {
        Ok(outcome) => {
            // Audit trail for every successful (or already-linked) call --
            // who did it, to what, and no token/password material, which
            // never passes through this function anyway. One structured
            // line per action so it greps cleanly.
            let outcome_str = match outcome {
                identity::LinkOutcome::Linked => "linked",
                identity::LinkOutcome::AlreadyLinked => "already_linked",
            };
            // (fu-e1, review follow-up) `provider`/`subject`/`username` are
            // `?` (Debug), not `%`: `identity::link_identity` only checks
            // these for emptiness (`require_nonempty`) and NUL-scrubs them
            // -- there is no charset restriction, and `username` can be an
            // OIDC-provisioned `format!("{provider}:{subject}")` built from
            // an unrestricted verified-claim `subject` (see
            // `resolve_or_provision_oidc`'s own doc comment). None of the
            // three is guaranteed free of control characters even on this
            // success path.
            tracing::info!(
                admin = %principal.0,
                action = "link_identity",
                outcome = outcome_str,
                provider = ?req.provider,
                subject = ?req.subject,
                username = ?req.username,
                "admin identity link"
            );
            match outcome {
                identity::LinkOutcome::Linked => {
                    let entry = identity::get_identity(&state.pool, &req.provider, &req.subject)
                        .await
                        .map_err(|_| AdminError::internal())?
                        .ok_or_else(AdminError::internal)?;
                    Ok((StatusCode::CREATED, Json(identity_routes::identity_view(&state, &entry).await?)))
                }
                identity::LinkOutcome::AlreadyLinked => Err(AdminError::conflict(
                    "already_linked",
                    "this identity is already linked",
                )),
            }
        }
        Err(e) if e.downcast_ref::<identity::UnknownUsername>().is_some() => Err(
            AdminError::not_found("no such user").with_field("username"),
        ),
        Err(e) if is_bad_request(&e) => {
            Err(invalid_identity(&e))
        }
        Err(e)
            if e.downcast_ref::<kubeclaw_store::rbac::ServicePrincipalRefused>()
                .is_some() =>
        {
            Err(AdminError::bad_request(
                "service_principal_refused",
                "identities cannot be linked to a service principal",
            )
            .with_field("username"))
        }
        Err(_) => Err(AdminError::internal()),
    }
}

struct UnlinkIdentityRequest {
    provider: String,
    subject: String,
}

/// `DELETE /admin/identities/:provider/:subject` (spec M15; no body, both segments percent-encoded -- a subject such as a Matrix
/// id `@alice:example.org` or one containing `/` must be encoded).
async fn unlink_identity_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath((provider, subject)): AdminPath<(String, String)>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let req = UnlinkIdentityRequest { provider, subject };

    // A10, symmetric with link_identity_route: resolve who this (provider,
    // subject) currently links to (if anyone -- no link means nothing to
    // guard, identity::unlink_identity's own `Ok(false)` -> 404 mapping
    // below is unchanged) and require the actor to dominate them before the
    // link is removed.
    // UNFILTERED lookup (`get_row`, not `resolve_principal`): a needs_relink row must still be guarded, or an
    // actor who does not dominate that user could unlink them.
    if let Some(target_id) = identity::get_row(&state.pool, &req.provider, &req.subject)
        .await
        .map_err(|_| AdminError::internal())?
        .map(|r| PrincipalId(r.user_id))
    {
        let actor_grants = state
            .policy
            .effective_grants(principal)
            .await
            .map_err(|_| AdminError::internal())?;
        let target_grants = escalation::user_reach(&state, target_id)
            .await
            .map_err(|_| AdminError::internal())?;
        if let Some(err) = escalation::not_dominated(&actor_grants, &target_grants) {
            escalation::log_refusal(
                &state.pool,
                principal,
                "user",
                &target_id.0.to_string(),
                "unlink_identity",
                &err,
            ).await;
            return Err(AdminError::forbidden_because(
                "escalation_refused",
                err.to_string(),
            ));
        }
    }

    match identity::unlink_identity_as(&state.pool, &req.provider, &req.subject, Some(principal.0)).await {
        Ok(true) => {
            // (fu-e1) same reasoning as `link_identity_route`'s log line.
            tracing::info!(
                admin = %principal.0,
                action = "unlink_identity",
                outcome = "unlinked",
                provider = ?req.provider,
                subject = ?req.subject,
                "admin identity unlink"
            );
            Ok(StatusCode::NO_CONTENT)
        }
        // Repeating an unlink (or unlinking a link that never existed: the two cannot be told apart) is `204` too.
        Ok(false) => Ok(StatusCode::NO_CONTENT),
        Err(e) if is_bad_request(&e) => {
            Err(invalid_identity(&e))
        }
        Err(_) => Err(AdminError::internal()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An engine that would allow everything but does not audit (what a dry-run view is): the access check refuses to rely on it.
    struct AllowsWithoutAuditing;

    #[async_trait::async_trait]
    impl PolicyEngine for AllowsWithoutAuditing {
        async fn authorize(&self, _req: &AuthzRequest) -> anyhow::Result<Decision> {
            Ok(Decision::Allow)
        }
        async fn effective_grants(
            &self,
            _principal: PrincipalId,
        ) -> anyhow::Result<kubeclaw_policy::PermissionSet> {
            Ok(kubeclaw_policy::PermissionSet(Vec::new()))
        }
        fn audits(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn the_admin_access_check_refuses_a_non_auditing_engine() {
        let r = require_admin_grant(
            &AllowsWithoutAuditing,
            PrincipalId(uuid::Uuid::new_v4()),
            "admin:users",
            Verb::Read,
        )
        .await;
        assert!(r.is_err(), "a non-auditing engine must never let an admin route proceed");
    }

    /// (S3-T4 fix round 3, code-quality review) `SessionStore::issue` must
    /// read `issued_at` from Postgres, not compute it locally -- proven
    /// here by showing issuance fails closed (creates no session at all)
    /// when that read cannot happen. If `issued_at` were ever changed back
    /// to a local `chrono::Utc::now()` call, this test would start failing
    /// (issuance would succeed with no database involved at all), which is
    /// exactly the regression this test exists to catch.
    ///
    /// No Docker/testcontainers dependency and no timing sensitivity:
    /// `connect_lazy` parses the URL but opens no connection, and the
    /// first real connection attempt -- triggered by `issue`'s own `SELECT
    /// now()` -- is a loopback TCP connect to a port nothing listens on,
    /// which the kernel refuses immediately and deterministically. There
    /// is no race window and nothing to be flaky about: either the
    /// connection can be established or it cannot, and on this address it
    /// never can.
    #[tokio::test]
    async fn issue_fails_closed_and_creates_no_session_when_the_database_is_unreachable() {
        // A short `acquire_timeout` (default 30s) keeps this test's own
        // runtime deterministic and fast -- a refused loopback connection
        // fails in microseconds, but the pool's default retry/backoff
        // window would otherwise pad every run of this test by up to 30
        // real seconds for no benefit.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://nobody:nothing@127.0.0.1:1/nope")
            .expect("connect_lazy only parses the URL, it never touches the network");
        let store = SessionStore::default();
        let principal = PrincipalId(Uuid::new_v4());

        let result = store.issue(&pool, principal).await;
        assert!(
            result.is_err(),
            "issuance must fail closed when the database is unreachable, not silently \
             succeed with a locally-computed timestamp: {:?}",
            result.as_ref().map(|i| i.expires_at)
        );
    }

    #[tokio::test]
    async fn revoke_removes_the_session_once() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let store = SessionStore::default();
        let id: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, status) VALUES ('rv', 'active') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
        let t = store.insert(&pool, PrincipalId(id), Duration::from_secs(60)).await;
        assert!(store.lookup(&pool, &t).await.unwrap().is_some());
        assert!(store.revoke(&pool, &t).await.unwrap());
        assert!(store.lookup(&pool, &t).await.unwrap().is_none());
        assert!(!store.revoke(&pool, &t).await.unwrap(), "second revoke finds nothing");
        assert!(!store.revoke(&pool, "never-issued").await.unwrap());
    }

    #[test]
    fn login_lookup_issues_no_in_process_cache() {
        let src = include_str!("mod.rs");
        let decl = src.find("struct SessionStore {").expect("SessionStore declaration");
        assert!(
            src[decl..].starts_with("struct SessionStore {}"),
            "SessionStore must hold no fields: sessions are read from Postgres on every request"
        );
    }
}
