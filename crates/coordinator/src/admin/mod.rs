//! The coordinator's admin REST surface (architecture §8): authenticate,
//! plus a handful of endpoints authorized by the existing ceiling RBAC on
//! `admin:*` resources -- no second authorization mechanism.
//!
//! Router style follows `reference/channel-http/src/main.rs` (axum, one
//! `AppState` behind `State`, handlers returning `Result<_, StatusCode>`).

use axum::extract::{ConnectInfo, FromRequest, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, Verb};
use kubeclaw_store::identity;
use kubeclaw_store::PrincipalId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use uuid::Uuid;

use self::access::{Access, AdminRoutes, Authed};
use crate::auth::{Authenticator, Credentials, Principal};
use crate::channel::registry::ConnectionRegistry;

pub mod access;
pub use access::RouteSpec;
mod access_grant_routes;
pub mod activity_api;
mod agent_routes;
pub mod agent_run_api;
mod api_key_routes;
pub mod approval_api;
mod approval_routes;
pub mod audit_export;
mod audit_routes;
mod binding_routes;
pub mod catalog_drift;
mod channel_instance_routes;
mod channel_token_routes;
mod conversation_routes;
pub(crate) use channel_token_routes::{
    audit_mint as audit_channel_token_mint, check_ttl, expires_at as channel_token_expires_at,
    mint_for_entries,
};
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
pub(crate) mod error;
pub use error::AdminError;
pub(crate) mod escalation;
pub mod grants;
mod group_routes;
mod identity_routes;
mod login_limiter;
pub mod pagination;
pub(crate) mod strict;
pub(crate) mod timefmt;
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
mod task_routes;
mod tool_surface_routes;
mod turn_routes;
mod usage_routes;
mod user_routes;
pub(crate) mod validation;
pub use validation::AgentLimits;

/// (fu-4, review follow-up) A drop-in replacement for `axum::Json<T>` on
/// every admin route: axum's own `JsonRejection` renders a 400 whose body
/// echoes the specific offending token verbatim (e.g. `{"password":
/// 12345678901234}` -- a number where a string was expected -- produces a
/// body containing `12345678901234`). Fine for a debugging tool, not fine
/// for a surface whose bodies can carry a password. This maps ANY
/// `JsonRejection` to a 400 `AdminError` with fixed message text instead (naming
/// the offending field when serde reports one, never its value), and is used
/// in place of `Json<T>` in every admin route that takes one.
pub(crate) struct AdminJson<T>(pub(crate) T);

#[async_trait::async_trait]
impl<T, S> FromRequest<S> for AdminJson<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = AdminError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => {
                // (fu-e4, review follow-up) Debug-level, and naming only
                // the rejection KIND (its axum variant) -- never the
                // rejection's own `Display`/`Debug` text, which for
                // `JsonDataError`/`JsonSyntaxError` wraps `serde_json`'s
                // message and can echo back fragments of the offending
                // request body (this struct's own doc comment describes
                // exactly that leak for the *response* body; the same
                // value must not leak into the log either).
                let kind = match &rejection {
                    axum::extract::rejection::JsonRejection::JsonDataError(_) => "json_data_error",
                    axum::extract::rejection::JsonRejection::JsonSyntaxError(_) => {
                        "json_syntax_error"
                    }
                    axum::extract::rejection::JsonRejection::MissingJsonContentType(_) => {
                        "missing_json_content_type"
                    }
                    axum::extract::rejection::JsonRejection::BytesRejection(_) => "bytes_rejection",
                    _ => "unknown",
                };
                tracing::debug!(kind, "admin json body rejected");
                Err(json_rejection_error(&rejection))
            }
        }
    }
}

/// [`AdminJson`] for a body that is optional: an absent or empty body (with or without a content type) yields
/// `T::default()`; a present body is parsed exactly as `AdminJson` would, so a malformed one is still a 400.
pub(crate) struct OptionalAdminJson<T>(pub(crate) T);

#[async_trait::async_trait]
impl<T, S> FromRequest<S> for OptionalAdminJson<T>
where
    T: serde::de::DeserializeOwned + Default,
    S: Send + Sync,
{
    type Rejection = AdminError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let (parts, body) = req.into_parts();
        let bytes =
            axum::body::Bytes::from_request(Request::from_parts(parts.clone(), body), state)
                .await
                .map_err(|_| {
                    AdminError::bad_request("invalid_body", "the request body could not be read")
                })?;
        if bytes.is_empty() {
            return Ok(Self(T::default()));
        }
        let req = Request::from_parts(parts, axum::body::Body::from(bytes));
        AdminJson::<T>::from_request(req, state)
            .await
            .map(|AdminJson(v)| Self(v))
    }
}

/// Maps a body rejection to the admin error shape. The message is fixed text
/// (never serde's, which can echo a rejected value); only the NAME of the
/// offending field is surfaced, and only when serde reports one: a
/// `serde_path_to_error` path prefix (`name: invalid type ...`), or a
/// `missing field `x`` / `unknown field `x``.
fn json_rejection_error(rejection: &axum::extract::rejection::JsonRejection) -> AdminError {
    use axum::extract::rejection::JsonRejection as R;
    match rejection {
        R::JsonDataError(_) => {
            let field = field_from_serde_text(&rejection.body_text());
            match field {
                Some(f) => AdminError::bad_request(
                    "invalid_body",
                    format!("the request body has a missing or invalid `{f}` field"),
                )
                .with_field(f),
                None => AdminError::bad_request(
                    "invalid_body",
                    "the request body does not match the expected shape",
                ),
            }
        }
        R::JsonSyntaxError(_) => {
            AdminError::bad_request("invalid_json", "the request body is not valid JSON")
        }
        R::MissingJsonContentType(_) => AdminError::bad_request(
            "invalid_content_type",
            "the request needs a `Content-Type: application/json` header",
        ),
        _ => AdminError::bad_request("invalid_body", "the request body could not be read"),
    }
}

/// Extracts a field NAME from axum's `JsonDataError` text, which looks like
/// `Failed to deserialize the JSON body into the target type: <path>: <serde msg>` or, with
/// an empty path, `...: missing field `x` at line 1 column 2`.
fn field_from_serde_text(text: &str) -> Option<String> {
    let rest = text.split_once("target type: ").map(|(_, r)| r)?;
    let ident = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '[' | ']' | '-'))
    };
    for marker in ["missing field `", "unknown field `"] {
        if let Some((_, after)) = rest.split_once(marker) {
            if let Some((name, _)) = after.split_once('`') {
                if ident(name) {
                    return Some(name.to_string());
                }
            }
        }
    }
    if let Some((path, _)) = rest.split_once(": ") {
        if ident(path) && path != "." {
            return Some(path.to_string());
        }
    }
    None
}

/// How long a bearer token issued by `POST /authenticate` stays valid.
const SESSION_TTL: Duration = Duration::from_secs(3600);

struct Session {
    principal: PrincipalId,
    expires_at: Instant,
    /// (S3-T4 fix round 2) Wall-clock time this token was issued --
    /// `Instant` (above) is monotonic but has no relationship to a
    /// Postgres `TIMESTAMPTZ`, so a second, wall-clock timestamp is needed
    /// to compare against `"user".status_changed_at`. This is the field
    /// that makes `enable` not silently resurrect a session issued before
    /// the principal was disabled: `authenticated_principal_with_kind` refuses any
    /// session whose `issued_at` predates the principal's most recent
    /// status transition, disable or enable either way.
    ///
    /// (fix round 3, code-quality review) Read from Postgres's own `now()`
    /// at issuance (`SessionStore::issue`), NOT `chrono::Utc::now()` on the
    /// coordinator process -- `status_changed_at` is a Postgres timestamp,
    /// and comparing it against a value from a DIFFERENT clock (the
    /// coordinator's) would compare two independent wall clocks with zero
    /// margin. On a topology where the coordinator and Postgres run on
    /// different hosts (any real Kubernetes deployment), clock drift
    /// between them could either resurrect a stale token (skew one way) or
    /// falsely reject a brand-new one (skew the other way). Sourcing both
    /// values from the SAME clock removes the skew entirely rather than
    /// merely bounding it with a margin.
    issued_at: chrono::DateTime<chrono::Utc>,
}

/// In-memory bearer-token store.
///
/// ponytail: tokens live only in this process's memory (lost on restart,
/// invisible to a second coordinator replica). Expired entries are swept on
/// every `issue` (and skipped on lookup); `revoke` backs `POST /admin/logout`.
/// Fine for a single-process install with a read-mostly, low-traffic admin
/// surface; upgrade path if
/// the coordinator ever runs more than one replica or needs sessions to
/// survive a restart: persist `(token_hash, principal, expires_at)` in
/// Postgres instead of this map.
///
/// (S3-T4 fix round 2) This is also why disable-time session revocation is
/// DB-anchored (`"user".status_changed_at`, checked on every lookup) rather
/// than sweeping this map on disable: a sweep here would only ever reach
/// whichever coordinator replica happened to serve the disable request,
/// silently missing every session held by another one the moment a second
/// replica exists. The DB check is correct regardless of how many replicas
/// exist.
#[derive(Default)]
struct SessionStore {
    sessions: RwLock<HashMap<String, Session>>,
}

impl SessionStore {
    /// (fix round 3) Takes `issued_at` from Postgres's own `now()` rather
    /// than the coordinator's wall clock -- see `Session::issued_at`'s doc
    /// comment for why. One extra query per login only: `/authenticate` is
    /// a rare, human-driven operation, never the hot per-request lookup
    /// path (`authenticated_principal_with_kind`, which does its own separate query
    /// already and does not go through this function at all). Fails
    /// closed on a DB error -- `?` propagates before any session is
    /// created, so a DB outage refuses login rather than issuing a session
    /// with no verifiable `issued_at`.
    async fn issue(&self, pool: &sqlx::PgPool, principal: PrincipalId) -> anyhow::Result<String> {
        let issued_at: chrono::DateTime<chrono::Utc> = kubeclaw_store::db::now(pool).await?;

        Ok(self.insert(principal, issued_at, SESSION_TTL).await)
    }

    /// Mints the token and stores the session, sweeping expired entries first.
    async fn insert(
        &self,
        principal: PrincipalId,
        issued_at: chrono::DateTime<chrono::Utc>,
        ttl: Duration,
    ) -> String {
        // High-entropy, machine-generated bearer token -- same construction
        // `seed-e2e-fixture` already uses for its channel credential.
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let now = Instant::now();
        let mut sessions = self.sessions.write().await;
        sessions.retain(|_, s| s.expires_at >= now);
        sessions.insert(
            token.clone(),
            Session {
                principal,
                expires_at: now + ttl,
                issued_at,
            },
        );
        token
    }

    /// Forgets `token` (logout). Returns whether it was present.
    async fn revoke(&self, token: &str) -> bool {
        self.sessions.write().await.remove(token).is_some()
    }

    async fn lookup(&self, token: &str) -> Option<(PrincipalId, chrono::DateTime<chrono::Utc>)> {
        let sessions = self.sessions.read().await;
        let session = sessions.get(token)?;
        if session.expires_at < Instant::now() {
            return None;
        }
        Some((session.principal, session.issued_at))
    }
}

/// `AdminState`'s namespace when none is configured (`KUBECLAW_JOB_RUNNER=none` leaves `KUBECLAW_NAMESPACE` unset; with no
/// cluster, nothing is spawned or looked up there, so the value only feeds the `workload.namespace` refusal).
pub const DEFAULT_KUBECLAW_NAMESPACE: &str = "kubeclaw";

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
    /// Brute-force limiter for `/authenticate` (per username and per source IP).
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
    /// The ceiling `warm.max_seconds` of a sandbox is validated against (`KUBECLAW_SANDBOX_WARM_MAX_SECONDS`).
    pub sandbox_warm_max_seconds: u64,
    /// The ceiling a volume class's `size_mib` is validated against (`KUBECLAW_VOLUME_MAX_MIB`).
    pub volume_max_mib: u64,
    /// The job runner, for deleting the warm sandbox pods of an erased conversation or user after its transaction commits (W8). `None`
    /// (tests): the sweep deletes them.
    pub jobs: Option<Arc<dyn crate::jobs::JobRunner>>,
    /// The operator ceiling `put_tool_route` warns `shm_mib` against (`KUBECLAW_TOOL_SHM_MAX_MIB`).
    pub tool_shm_max_mib: u32,
    /// The operator's egress profiles (`KUBECLAW_EGRESS_PROFILES_PATH`); `put_tool_route` warns a bound name
    /// registered with another image (P10). Empty = no warnings.
    pub egress_profiles: Arc<crate::egress::EgressProfiles>,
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
    /// Open `GET /v1/approvals/events` streams, capped per process and per principal.
    pub approval_streams: approval_api::ApprovalStreams,
    /// Open `GET /v1/activity/events` streams, capped per process and per principal (counted apart from the approvals streams).
    pub activity_streams: activity_api::ActivityStreams,
    /// Open `GET /admin/audit/authz/export` streams (8 in total, 2 per principal; counted apart from the event streams).
    pub audit_export_streams: audit_export::AuditExportStreams,
    /// The conversations a principal is a roster member of, for the activity API's member level (spec 6.1).
    pub member_source: Arc<dyn crate::activity::access::MemberSource>,
    /// How often an approvals stream sends a keepalive and re-checks its credential (spec section 4.5).
    pub approval_keepalive: Duration,
    /// How long `POST /v1/approvals/:id/decision` waits for the gate's acknowledgement before answering 202.
    pub approval_ack_wait: Duration,
    /// What an agent profile PUT is checked against: the coordinator model, the allowed models (`KUBECLAW_GATEWAY_ALLOWED_MODELS` plus the routed models) and
    /// `KUBECLAW_MAX_OUTPUT_TOKENS`. A required argument of `new`: there is no default to forget.
    pub agent_limits: AgentLimits,
    /// `KUBECLAW_AGENT_RUN_API`: while false every `/v1/agent-runs` route answers `404 agent_run_api_disabled` (after authentication).
    pub agent_run_api_enabled: bool,
    /// Starts the external API's runs. A `Weak`, so the launcher stays owned by the wiring alone; a dead or absent starter is a 503.
    pub agent_run_api: Option<std::sync::Weak<dyn crate::turn::agent::api::ApiRunStarter>>,
    /// Open `GET /v1/agent-runs/:id?wait=` long-polls, capped per process and per principal.
    pub agent_run_waiters: agent_run_api::AgentRunWaiters,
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
            pool,
            catalog,
            connections,
            keyring,
            turns,
            sessions: SessionStore::default(),
            login_limiter: login_limiter::LoginLimiter::default(),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            conversation_busy_wait: crate::channel::delete::DEFAULT_BUSY_WAIT,
            loop_health: crate::supervise::LoopHealth::global(),
            background_max_seconds: crate::config::BackgroundConfig::default().max_deadline_seconds,
            tool_scratch_max_mib: crate::config::DEFAULT_TOOL_SCRATCH_MAX_MIB,
            sandbox_warm_max_seconds: crate::config::DEFAULT_SANDBOX_WARM_MAX_SECONDS,
            volume_max_mib: crate::config::DEFAULT_VOLUME_MAX_MIB,
            conversation_retention_days: 0,
            jobs: None,
            tool_shm_max_mib: crate::config::DEFAULT_TOOL_SHM_MAX_MIB,
            egress_profiles: Arc::new(crate::egress::EgressProfiles::default()),
            llm_credential_ids: Arc::from(Vec::<String>::new()),
            kubeclaw_namespace: DEFAULT_KUBECLAW_NAMESPACE.to_string(),
            health: crate::capability::health::CapabilityHealth::disabled(),
            secret_writer: Arc::new(crate::secrets::writer::UnconfiguredSecretWriter),
            secrets: Arc::new(crate::secrets::SecretsConfig::default()),
            admin_oidc_audience: None,
            usage: Default::default(),
            channel_token_max_ttl_secs: crate::config::DEFAULT_CHANNEL_TOKEN_MAX_TTL_SECS,
            access_grant_max_ttl_secs: None,
            channel_verifiers,
            approval_streams: approval_api::ApprovalStreams::default(),
            activity_streams: activity_api::ActivityStreams::default(),
            audit_export_streams: audit_export::AuditExportStreams::default(),
            member_source: Arc::new(crate::activity::access::NoMembers),
            approval_keepalive: approval_api::KEEPALIVE,
            approval_ack_wait: approval_api::ACK_WAIT,
            agent_limits,
            agent_run_api_enabled: false,
            agent_run_api: None,
            agent_run_waiters: agent_run_api::AgentRunWaiters::default(),
        }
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

    /// Test-only: shortens the decision acknowledgement wait.
    pub fn with_approval_ack_wait(mut self, d: Duration) -> Self {
        self.approval_ack_wait = d;
        self
    }

    /// Test-only: replaces the approvals stream caps (production: 64 per process, 4 per principal).
    pub fn with_approval_stream_caps(mut self, global: usize, per_principal: usize) -> Self {
        self.approval_streams = approval_api::ApprovalStreams::with_caps(global, per_principal);
        self
    }

    /// Test-only: replaces the activity stream caps (production: 64 per process, 4 per principal).
    pub fn with_activity_stream_caps(mut self, global: usize, per_principal: usize) -> Self {
        self.activity_streams = activity_api::ActivityStreams::with_caps(global, per_principal);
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

    /// The job runner erase routes delete warm sandbox pods with (W8).
    pub fn with_jobs(mut self, jobs: Arc<dyn crate::jobs::JobRunner>) -> Self {
        self.jobs = Some(jobs);
        self
    }

    /// The ceiling `warm.max_seconds` is validated against (`KUBECLAW_SANDBOX_WARM_MAX_SECONDS`).
    pub fn with_sandbox_warm_max_seconds(mut self, seconds: u64) -> Self {
        self.sandbox_warm_max_seconds = seconds;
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

    /// The operator ceiling `put_tool_route` warns `shm_mib` against (`KUBECLAW_TOOL_SHM_MAX_MIB`).
    pub fn with_tool_shm_max_mib(mut self, mib: u32) -> Self {
        self.tool_shm_max_mib = mib;
        self
    }

    /// The loaded profiles file `put_tool_route` warns against (P10).
    pub fn with_egress_profiles(mut self, profiles: Arc<crate::egress::EgressProfiles>) -> Self {
        self.egress_profiles = profiles;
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
        .merge(audit_export::stream_routes())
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
    router_routes()
        .finish()
        .0
        .route_layer(layer())
        .layer(axum::middleware::from_fn_with_state(
            request_timeout,
            crate::net::request_timeout_layer,
        ))
        .with_state(state)
        .merge(streams)
        .merge(crate::net::healthz_router(health))
}

/// Any valid credential and nothing else (`logout`, `whoami`).
const AUTHED: Access = Access::Authenticated { handler_enforced: None };

/// The self-service API-key routes: the caller is the key's owner, or holds `admin:users` with the route's verb (the handler checks
/// this after loading the target user).
const SELF_OR_ADMIN_KEYS: Access = Access::Authenticated {
    handler_enforced: Some("self, or admin:users with the route's verb"),
};

/// The main (request-timeout-bounded) routes: the admin REST surface plus the approvals and activity list/get routes.
fn router_routes() -> AdminRoutes {
    AdminRoutes::new()
        .post("/authenticate", authenticate, Access::Public)
        .post("/admin/logout", logout, AUTHED)
        .get("/admin/users", list_users, Access::read("admin:users"))
        .post("/admin/users", user_routes::create_user_route, Access::admin("admin:users"))
        .get("/admin/users/:username", user_routes::get_user_route, Access::read("admin:users"))
        .post("/admin/users/:username/password", user_routes::set_password_route, Access::admin("admin:users"))
        .post("/admin/users/:username/disable", user_routes::disable_user_route, Access::admin("admin:users"))
        .post("/admin/users/:username/erase", user_routes::erase_user_route, Access::admin("admin:users"))
        .post("/admin/users/:username/enable", user_routes::enable_user_route, Access::admin("admin:users"))
        .post("/admin/users/:username/approve", user_routes::approve_user_route, Access::admin("admin:users"))
        .put("/admin/users/:username/integration", user_routes::set_integration_route, Access::admin("admin:users"))
        .get("/admin/users/:username/api-keys", api_key_routes::list_api_keys_route, SELF_OR_ADMIN_KEYS)
        .post("/admin/users/:username/api-keys", api_key_routes::create_api_key_route, SELF_OR_ADMIN_KEYS)
        .delete("/admin/users/:username/api-keys", api_key_routes::revoke_all_api_keys_route, Access::admin("admin:users"))
        .get("/admin/users/:username/api-keys/:id", api_key_routes::get_api_key_route, SELF_OR_ADMIN_KEYS)
        .delete("/admin/users/:username/api-keys/:id", api_key_routes::revoke_api_key_route, SELF_OR_ADMIN_KEYS)
        .get("/admin/registration", registration_routes::get_registration_route, Access::read("admin:registration"))
        .put("/admin/registration", registration_routes::put_registration_route, Access::admin("admin:registration"))
        .merge(approval_api::routes())
        .merge(agent_run_api::routes())
        .merge(tool_call_api::routes())
        .merge(activity_api::routes())
        .merge(access_grant_routes::routes())
        .merge(delegated_api::routes())
        .merge(delegated_approvals::routes())
        .merge(delegated_activity::routes())
        .merge(delegated_runs::routes())
        .merge(delegated_audit::routes())
        .get("/admin/whoami", whoami, AUTHED)
        .get("/admin/identities", identity_routes::list_identities_route, Access::read("admin:users"))
        .post("/admin/identities", link_identity_route, Access::admin("admin:users"))
        .get("/admin/identities/:provider/:subject", identity_routes::get_identity_route, Access::read("admin:users"))
        .delete("/admin/identities/:provider/:subject", unlink_identity_route, Access::admin("admin:users"))
        .post("/admin/identities/clear-relink", identity_routes::clear_relink_route, Access::admin("admin:users"))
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
        .get("/admin/volumes/orphans", volume_routes::list_orphans_route, Access::read("admin:volumes"))
        .post("/admin/volumes/orphans/release", volume_routes::release_orphans_route, Access::admin("admin:volumes"))
        .put("/admin/volumes/orphans", volume_routes::put_reserved_name_route, Access::admin("admin:volumes"))
        .delete("/admin/volumes/orphans", volume_routes::delete_reserved_name_route, Access::admin("admin:volumes"))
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
        .delete("/admin/schedules/:id", schedule_routes::cancel_schedule_route, Access::admin("admin:schedules"))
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
        .get("/admin/approvals", approval_routes::list_approvals_route, Access::read("admin:approvals"))
        .get("/admin/approvals/:id", approval_routes::get_approval_route, Access::read("admin:approvals"))
        .post("/admin/approvals/:id/deny", approval_routes::deny_approval_route, Access::admin("admin:approvals"))
        .get("/admin/tasks", task_routes::list_tasks_route, Access::read("admin:tasks"))
        .get("/admin/tasks/:id", task_routes::get_task_route, Access::read("admin:tasks"))
        .delete("/admin/tasks/:id", task_routes::cancel_task_route, Access::admin("admin:tasks"))
        .get("/admin/turns", turn_routes::list_turns_route, Access::read("admin:turns"))
        .get("/admin/turns/:turn_id", turn_routes::get_turn_route, Access::read("admin:turns"))
        .delete("/admin/turns/:turn_id", turn_routes::cancel_turn_route, Access::admin("admin:turns"))
        .get("/admin/groups", group_routes::list_groups_route, Access::read("admin:groups"))
        .post("/admin/groups", group_routes::create_group_route, Access::admin("admin:groups"))
        .get("/admin/groups/:name", group_routes::get_group_route, Access::read("admin:groups"))
        .delete("/admin/groups/:name", group_routes::delete_group_route, Access::admin("admin:groups"))
        .get("/admin/groups/:name/members", group_routes::list_group_members_route, Access::read("admin:groups"))
        .put("/admin/groups/:name/members/:username", group_routes::add_group_member_route, Access::admin("admin:groups"))
        .delete("/admin/groups/:name/members/:username", group_routes::remove_group_member_route, Access::admin("admin:groups"))
        .get("/admin/audit/authz", audit_routes::list_authz_audit_route, Access::read("admin:audit"))
}

#[derive(Serialize)]
struct AuthenticateResponse {
    token: String,
}

/// No auth required (this IS the login endpoint). On failure, returns a
/// bare 401 with no body at all -- not even a generic error string -- so
/// there is nothing in the response for "unknown username" and "wrong
/// password" to differ on, and no `anyhow::Error`'s `Display` (which
/// stringifies whatever the failing check said) ever reaches the wire.
///
/// Throttled (`login_limiter`): while the attempted username or the TCP peer
/// IP is backed off, the request is refused with 429 + `Retry-After` BEFORE
/// the authenticator runs. `X-Forwarded-For` is deliberately not consulted:
/// it is client-controlled. Every refusal and every failure writes an audit
/// row (never the password).
async fn authenticate(
    State(state): State<Arc<AdminState>>,
    peer: Option<ConnectInfo<std::net::SocketAddr>>,
    AdminJson(creds): AdminJson<Credentials>,
) -> Response {
    let ip = peer
        .map(|ConnectInfo(a)| a.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let username = match &creds {
        Credentials::Local { username, .. } => username.as_str(),
        Credentials::Oidc { .. } => "",
    };
    // #89: decided before the limiter, so a feature that is off is neither counted as a failed login nor audited as one.
    if matches!(creds, Credentials::Oidc { .. }) && !state.authenticator.supports_oidc() {
        return AdminError::new(
            StatusCode::NOT_IMPLEMENTED,
            "admin_oidc_disabled",
            "admin OIDC login is not enabled on this coordinator (KUBECLAW_ADMIN_OIDC_AUDIENCE is not set)",
        )
        .into_response();
    }
    let reservation = match state.login_limiter.reserve(username, &ip) {
        Ok(r) => r,
        Err(refused) => {
            // One audit row per key per backoff window, not one per request.
            if refused.audit {
                audit_login_failure(&state, "throttled", username, &ip).await;
            }
            let mut resp = AdminError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "login_throttled",
                "too many failed login attempts; retry later",
            )
            .into_response();
            // Whole seconds, rounded up.
            let secs = refused.wait.as_millis().div_ceil(1000).max(1);
            if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut()
                    .insert(axum::http::header::RETRY_AFTER, v);
            }
            return resp;
        }
    };
    let Ok(Principal::User(id)) = state.authenticator.authenticate(&creds).await else {
        reservation.failure();
        audit_login_failure(&state, "bad_credentials", username, &ip).await;
        return StatusCode::UNAUTHORIZED.into_response();
    };
    reservation.success();
    // (fix round 3) Fails closed: a DB error here means no session is
    // created at all, never a session with an unverifiable `issued_at`.
    match state.sessions.issue(&state.pool, id).await {
        Ok(token) => Json(AuthenticateResponse { token }).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Best effort: an audit-store outage must not turn a 401/429 into a 500
/// (the refusal itself is already decided), but is logged.
async fn audit_login_failure(state: &AdminState, class: &str, username: &str, ip: &str) {
    if let Err(e) =
        kubeclaw_store::audit::insert_login_failure_audit(&state.pool, class, username, ip).await
    {
        tracing::warn!(error = %e, class, "writing the login-failure audit row failed");
    }
}

/// `POST /admin/logout`: revokes the bearer session token (204). A missing,
/// unknown or already-revoked token is 401, like every authenticated route.
async fn logout(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    headers: HeaderMap,
) -> Result<StatusCode, AdminError> {
    let token = bearer_token(&headers).ok_or_else(AdminError::unauthorized)?;
    if token.starts_with(kubeclaw_store::api_key::KEY_PREFIX) {
        return Err(AdminError::bad_request(
            "not_a_session",
            "an API key is not a session; revoke it with DELETE /admin/users/:username/api-keys/:id",
        ));
    }
    state.sessions.revoke(token).await;
    Ok(StatusCode::NO_CONTENT)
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
        .lookup(token)
        .await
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
    created_after: Option<String>,
}

async fn list_users(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    pagination::AdminQuery(q): pagination::AdminQuery<ListUsersQuery>,
) -> Result<Json<pagination::Page<user_routes::UserSummary>>, AdminError> {
    let page = pagination::PageQuery {
        limit: q.limit,
        cursor: q.cursor.clone(),
    }
    .resolve()?;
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
    let created_after = match q.created_after.as_deref() {
        None => None,
        Some(s) => Some(
            chrono::DateTime::parse_from_rfc3339(s)
                .map_err(|_| {
                    AdminError::bad_request(
                        "invalid_created_after",
                        "created_after must be an RFC 3339 timestamp (encode a '+' offset as %2B, or use Z)",
                    )
                    .with_field("created_after")
                })?
                .with_timezone(&chrono::Utc),
        ),
    };

    // `created_at > $4` is NULL for pre-upgrade rows (created_at NULL), which excludes them.
    let rows: Vec<user_routes::UserRow> =
        kubeclaw_store::rbac::list_users_page(&state.pool, after, page.limit + 1, status, created_after)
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

#[derive(Serialize)]
struct WhoamiResponse {
    user_id: String,
    username: String,
}

/// Requires a valid bearer token but no additional grant -- "who am I"
/// answers with the caller's own identity, which needs no `admin:*`
/// permission beyond having authenticated at all.
async fn whoami(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
) -> Result<Json<WhoamiResponse>, AdminError> {
    let username: String = kubeclaw_store::rbac::username_by_id(&state.pool, principal.0)
        .await
        .and_then(|name| name.ok_or(sqlx::Error::RowNotFound))
        .map_err(|_| AdminError::internal())?;

    Ok(Json(WhoamiResponse {
        user_id: principal.0.to_string(),
        username,
    }))
}

#[derive(Deserialize)]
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

/// `POST /admin/identities` (spec M15). Thin wiring over
/// `kubeclaw_store::identity::link_identity` -- that function is the
/// create-only property's (and the `channel:`-only scoping's) only
/// implementation; this handler adds nothing but the authn/authz gate, the
/// outcome-to-status mapping, and the audit log line.
async fn link_identity_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminJson(req): AdminJson<LinkIdentityRequest>,
) -> Result<(StatusCode, Json<kubeclaw_store::identity::RelinkEntry>), AdminError> {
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
                    Ok((StatusCode::CREATED, Json(entry)))
                }
                identity::LinkOutcome::AlreadyLinked => Err(AdminError::conflict(
                    "already_linked",
                    "this identity is already linked",
                )),
            }
        }
        Err(e) if e.downcast_ref::<identity::UnknownUsername>().is_some() => Err(
            AdminError::not_found(format!("no user named `{}`", req.username))
                .with_field("username"),
        ),
        Err(e) if is_bad_request(&e) => {
            Err(AdminError::bad_request("invalid_identity", e.to_string()))
        }
        Err(e)
            if e.downcast_ref::<kubeclaw_store::rbac::ServicePrincipalRefused>()
                .is_some() =>
        {
            Err(AdminError::bad_request(
                "service_principal_refused",
                "identities cannot be linked to a service principal",
            ))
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
    axum::extract::Path((provider, subject)): axum::extract::Path<(String, String)>,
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
        Ok(false) => Err(AdminError::not_found("no such identity link")),
        Err(e) if is_bad_request(&e) => {
            Err(AdminError::bad_request("invalid_identity", e.to_string()))
        }
        Err(_) => Err(AdminError::internal()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
             succeed with a locally-computed timestamp: {result:?}"
        );
        assert!(
            store.sessions.read().await.is_empty(),
            "a failed issuance must leave no session behind"
        );
    }

    #[tokio::test]
    async fn issuing_sweeps_expired_sessions_and_keeps_live_ones() {
        let store = SessionStore::default();
        let p = PrincipalId(Uuid::new_v4());
        let now = chrono::Utc::now();
        let stale = store.insert(p, now, Duration::from_millis(1)).await;
        let live = store.insert(p, now, Duration::from_secs(60)).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let fresh = store.insert(p, now, Duration::from_secs(60)).await;
        let sessions = store.sessions.read().await;
        assert!(
            !sessions.contains_key(&stale),
            "expired entry must be swept"
        );
        assert!(sessions.contains_key(&live) && sessions.contains_key(&fresh));
        assert_eq!(sessions.len(), 2);
    }

    #[tokio::test]
    async fn revoke_removes_the_session_once() {
        let store = SessionStore::default();
        let t = store
            .insert(
                PrincipalId(Uuid::new_v4()),
                chrono::Utc::now(),
                Duration::from_secs(60),
            )
            .await;
        assert!(store.lookup(&t).await.is_some());
        assert!(store.revoke(&t).await);
        assert!(store.lookup(&t).await.is_none());
        assert!(!store.revoke(&t).await, "second revoke finds nothing");
        assert!(!store.revoke("never-issued").await);
    }
}
