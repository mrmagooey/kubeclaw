//! The workload gateway (docs/specs/2026-10-02-v2-capability-composition.md):
//! a second HTTP listener, reachable by workloads only through the broker's
//! `kubeclaw-gateway` passthrough route. Every request runs the ordered
//! pipeline in `admit` (spec §4.7); any failure ends the request with an
//! error rendered in the route's shape (Anthropic for `/v1/messages` and `/mcp`,
//! OpenAI for `/v1/embeddings` and `/v1/chat/completions`, see `error::ErrorShape`)
//! and NO later step runs.

pub mod agent_runs;
mod agent_runs_bg;
pub mod attachments;
pub mod broker_jobs;
pub mod chat;
pub mod credentials;
pub mod egress_events;
pub mod embeddings;
pub mod error;
pub mod exchange;
pub(crate) mod export_token;
pub mod exports;
mod forward_step;
mod peer_routes;
pub(crate) mod inflight;
pub mod listing;
pub mod mcp;
pub(crate) mod nested_rules;
pub mod metrics;
pub(crate) mod nested_approval;
pub mod messages;
pub(crate) mod notices;
pub mod operation;
pub mod permits;
pub mod scope;
pub(crate) mod service_window;
pub mod task_self;
mod task_state;
pub mod tasks;
pub mod token_review;
pub(crate) mod wire;

use crate::capability::{CapabilityClient, HttpMcpClient};
use crate::llm::upstream::UpstreamClient;
use crate::quota::{self, QuotaDecision, QuotaKind};
use crate::turn::live::{BudgetOutcome, LiveTurns};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use error::Reason;
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, Verb};
use kubeclaw_store::{registry, ChannelInstanceId, PrincipalId};
use sqlx::PgPool;
use std::sync::Arc;
use tokio::sync::Semaphore;

pub const BODY_CAP_BYTES: usize = 4 * 1024 * 1024;
/// Pre-auth body read deadline: the in-flight permit is held while the body
/// is read, so a stalled client must not pin it (slowloris). Deliberately NOT
/// a whole-request timeout, which would kill SSE streams.
pub const BODY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Overall deadline of one `/mcp` request after its body is read: a callee call timeout, 5 s of slack and two listing deadlines (a
/// `tools/call` lists its tool first, and the listing may also wait up to `LIST_TOOLS_DEADLINE` for another caller's listing of the
/// same key). A hung callee must not pin an in-flight permit.
pub const MCP_REQUEST_DEADLINE: std::time::Duration = std::time::Duration::from_secs(
    crate::capability::CAPABILITY_CALL_TIMEOUT.as_secs() + 5 + 2 * crate::capability::mcp::LIST_TOOLS_DEADLINE.as_secs(),
);

pub const EMBEDDINGS_UPSTREAM_ENV: &str = "KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM";
pub const EMBEDDINGS_PATH_ENV: &str = "KUBECLAW_GATEWAY_EMBEDDINGS_PATH";
pub const EMBEDDINGS_MODELS_ENV: &str = "KUBECLAW_GATEWAY_EMBEDDINGS_MODELS";
pub const EMBEDDINGS_MAX_RESPONSE_BYTES_ENV: &str =
    "KUBECLAW_GATEWAY_EMBEDDINGS_MAX_RESPONSE_BYTES";
pub const CHAT_UPSTREAM_ENV: &str = "KUBECLAW_GATEWAY_CHAT_UPSTREAM";
pub const CHAT_PATH_ENV: &str = "KUBECLAW_GATEWAY_CHAT_PATH";
pub const CHAT_MODELS_ENV: &str = "KUBECLAW_GATEWAY_CHAT_MODELS";
pub const CHAT_MAX_RESPONSE_BYTES_ENV: &str = "KUBECLAW_GATEWAY_CHAT_MAX_RESPONSE_BYTES";
pub const DEFAULT_EMBEDDINGS_PATH: &str = "/v1/embeddings";
pub const DEFAULT_CHAT_PATH: &str = "/v1/chat/completions";
/// Shared by every upstream-backed operation (was `DEFAULT_EMBEDDINGS_MAX_RESPONSE_BYTES`).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// 64 in flight x 16 MiB bounds the worst-case buffered memory at 1 GiB (G4 R5, risk 158).
pub const MAX_RESPONSE_BYTES_CEILING: usize = 16 * 1024 * 1024;
const MAX_RESPONSE_BYTES_FLOOR: usize = 1024;

/// One upstream-backed operation's settings (spec §3.6; G4 §3.6). Present only when its
/// upstream is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamConfig {
    /// A broker catalog entry id; also the credential id minted into the coordinator token.
    /// Operator-named, hence a credential the coordinator will spend (the operator is trusted).
    pub upstream: String,
    pub path: String,
    /// Exact-match allow-list; never empty.
    pub models: Vec<String>,
    pub max_response_bytes: usize,
}
/// The embeddings operation's settings (the name G4 shipped; tests and callers keep it).
pub type EmbeddingsConfig = UpstreamConfig;
/// The chat operation's settings.
pub type ChatConfig = UpstreamConfig;

/// The environment names and display name of one operation: the ONLY thing that differs
/// between the configuration of two upstream-backed operations.
pub(crate) struct OperationEnv {
    pub name: &'static str,
    pub upstream: &'static str,
    pub path: &'static str,
    pub models: &'static str,
    pub max_response_bytes: &'static str,
    pub default_path: &'static str,
}
pub(crate) const EMBEDDINGS_ENV: OperationEnv = OperationEnv {
    name: "embeddings",
    upstream: EMBEDDINGS_UPSTREAM_ENV,
    path: EMBEDDINGS_PATH_ENV,
    models: EMBEDDINGS_MODELS_ENV,
    max_response_bytes: EMBEDDINGS_MAX_RESPONSE_BYTES_ENV,
    default_path: DEFAULT_EMBEDDINGS_PATH,
};
pub(crate) const CHAT_ENV: OperationEnv = OperationEnv {
    name: "chat",
    upstream: CHAT_UPSTREAM_ENV,
    path: CHAT_PATH_ENV,
    models: CHAT_MODELS_ENV,
    max_response_bytes: CHAT_MAX_RESPONSE_BYTES_ENV,
    default_path: DEFAULT_CHAT_PATH,
};

/// [`GatewayConfig::model_lines`] for one upstream-backed operation (`route` is the gateway's route, not the upstream path).
fn upstream_line(env: &OperationEnv, route: &str, cfg: Option<&UpstreamConfig>) -> String {
    match cfg {
        Some(c) => format!("gateway {route} allows models [{}] ({})", c.models.join(", "), env.models),
        None => format!("gateway {route} is not configured ({} unset)", env.upstream),
    }
}

/// A conservative catalog id: lowercase ASCII letters, digits, `-` and `_`; 1..=63 characters.
fn valid_catalog_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Starts with exactly one `/`, at most 256 bytes, `[A-Za-z0-9/_.~-]` only (so no `?`, `#`,
/// `\\`, whitespace or control character), and no `..` anywhere, no `//`, no empty or `.`
/// segment. The path is appended to a credentialed upstream URL, so a typo must not escape it.
fn valid_upstream_path(p: &str) -> bool {
    p.len() > 1
        && p.len() <= 256
        && p.starts_with('/')
        && !p.contains("..")
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b'~' | b'-'))
        && p[1..].split('/').all(|s| !s.is_empty() && s != ".")
}

fn upstream_from_lookup(
    get: &impl Fn(&str) -> Option<String>,
    env: &OperationEnv,
) -> anyhow::Result<Option<UpstreamConfig>> {
    let set = |k: &str| {
        get(k)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let Some(upstream) = set(env.upstream) else {
        // A typo in ONE of the names must not silently leave the operation disabled.
        for stray in [env.path, env.models, env.max_response_bytes] {
            if set(stray).is_some() {
                anyhow::bail!(
                    "{stray} is set but {} is not: the {} operation would stay disabled",
                    env.upstream,
                    env.name
                );
            }
        }
        return Ok(None);
    };
    anyhow::ensure!(
        valid_catalog_id(&upstream),
        "{} must be a catalog entry id (lowercase letters, digits, '-' and '_', at most 63 characters)",
        env.upstream
    );
    anyhow::ensure!(
        upstream != kubeclaw_proto::GATEWAY_CATALOG_ID,
        "{} must not be the gateway's own catalog entry (a request loop)",
        env.upstream
    );
    let path = set(env.path).unwrap_or_else(|| env.default_path.to_string());
    anyhow::ensure!(
        valid_upstream_path(&path),
        "{} must start with one '/', be at most 256 bytes of [A-Za-z0-9/_.~-] and have no '..', empty or '.' segment",
        env.path
    );
    let models = parse_models(set(env.models));
    anyhow::ensure!(
        !models.is_empty(),
        "{} must list at least one model when {} is set",
        env.models,
        env.upstream
    );
    let max_response_bytes = parse_num(
        env.max_response_bytes,
        set(env.max_response_bytes),
        DEFAULT_MAX_RESPONSE_BYTES,
        MAX_RESPONSE_BYTES_FLOOR,
    )?;
    anyhow::ensure!(
        max_response_bytes <= MAX_RESPONSE_BYTES_CEILING,
        "{} must be at most {MAX_RESPONSE_BYTES_CEILING}",
        env.max_response_bytes
    );
    Ok(Some(UpstreamConfig {
        upstream,
        path,
        models,
        max_response_bytes,
    }))
}

/// These take `&Option<UpstreamConfig>` on purpose: an unconfigured operation (`None`) must
/// FAIL CLOSED (`OperationNotConfigured`, a zero response cap, no model admitted), so no caller
/// can reach a default route, an unlimited cap or an allow-all model list by forgetting to check.
impl UpstreamConfig {
    /// The upstream route, or `OperationNotConfigured` (answered before any other step).
    pub(crate) fn route(
        cfg: &Option<UpstreamConfig>,
    ) -> Result<crate::llm::upstream::UpstreamRoute, Reason> {
        let c = cfg.as_ref().ok_or(Reason::OperationNotConfigured)?;
        Ok(crate::llm::upstream::UpstreamRoute {
            entry_id: c.upstream.clone(),
            path: c.path.clone(),
        })
    }
    /// The buffered-response cap: 0 (everything is over the cap) when unconfigured, never
    /// "unlimited".
    pub(crate) fn response_cap(cfg: &Option<UpstreamConfig>) -> usize {
        cfg.as_ref().map_or(0, |c| c.max_response_bytes)
    }
    /// The request's `model` as an exact (no trim, no case-fold) member of the allow-list.
    /// Not a string or absent: 400 `model must be a string`; not listed: `model_not_allowed`;
    /// an unconfigured operation fails closed.
    pub(crate) fn require_model<'a>(
        cfg: &Option<UpstreamConfig>,
        model: Option<&'a wire::Scalar>,
    ) -> Result<&'a str, Reason> {
        let Some(wire::Scalar::Str(model)) = model else {
            return Err(Reason::InvalidRequest(
                "invalid_request_error: model must be a string",
            ));
        };
        let c = cfg.as_ref().ok_or(Reason::OperationNotConfigured)?;
        if !c.models.iter().any(|m| m == model) {
            return Err(Reason::ModelNotAllowed);
        }
        Ok(model)
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayConfig {
    /// Empty means "default to the turn model" -- see `with_default_model`.
    pub allowed_models: Vec<String>,
    pub max_tokens_cap: u64,
    pub max_nested_calls_per_turn: u32,
    /// Per-task nested-call budget (a database counter, spec background-tasks §8 R16).
    pub max_nested_calls_per_task: u32,
    pub max_depth: u8,
    /// `KUBECLAW_IDENTITY_TOKEN_MAX_BYTES` (spec §3.4): the byte budget of one full
    /// encoded identity token. Read here because this is where the coordinator's env
    /// parsing lives; the turn loop gets the same value through `TurnDeps`.
    pub identity_token_max_bytes: usize,
    /// `None` = the embeddings operation is not configured (`404 operation_not_configured`).
    pub embeddings: Option<UpstreamConfig>,
    /// `None` = the chat operation is not configured (`404 operation_not_configured`).
    pub chat: Option<UpstreamConfig>,
    /// `KUBECLAW_GATEWAY_RUN_SCOPE` (C3): `enforce` (default) or `audit`. Whether a nested `/mcp` call from an agent run is held to
    /// the run's `effective_tools` and its API key's `tool_scope`.
    pub run_scope: scope::ScopeMode,
    /// `KUBECLAW_GATEWAY_MAX_PRE_AUTH` (C4): the pool taken before authentication on every route but agent runs.
    pub max_pre_auth: usize,
    /// The route pools and their per-caller caps (C4).
    pub pools: permits::PoolConfig,
    /// `KUBECLAW_GATEWAY_MESSAGES_SERVER_TOOLS` (D8): tool `type` prefixes the gateway lets through on
    /// `/v1/messages` and `/v1/chat/completions` (case-sensitive; empty = only user-defined and `custom`
    /// tools on messages, only `function` on chat). The prefix `web_search` also allows chat's `web_search_options`.
    pub messages_server_tools: Vec<String>,
    /// `KUBECLAW_GATEWAY_MAX_SERVICE_CALLS_PER_MINUTE` (D12): the charged calls (LLM, embeddings, chat, `/mcp` `tools/call`) one
    /// service principal may make through one capability in a fixed 60 s window; over it, 429 `service_budget_exceeded`.
    pub max_service_calls_per_minute: u32,
}

/// The switch for guards on service-mode `/mcp` calls (C8).
const SERVICE_GUARDS_ENV: &str = "KUBECLAW_GATEWAY_SERVICE_GUARDS";

/// `on` (default) or `off`; anything else fails startup.
fn parse_service_guards(raw: Option<String>) -> anyhow::Result<bool> {
    match raw.as_deref().map(str::trim) {
        None | Some("") | Some("on") => Ok(true),
        Some("off") => Ok(false),
        Some(other) => anyhow::bail!("{SERVICE_GUARDS_ENV} must be `on` or `off`, got {other:?}"),
    }
}

/// The operator allow-list of `/v1/messages` tool type prefixes (D8), parsed like `parse_models`.
pub const MESSAGES_SERVER_TOOLS_ENV: &str = "KUBECLAW_GATEWAY_MESSAGES_SERVER_TOOLS";

/// A comma-separated model list: trimmed, empty entries dropped.
fn parse_models(raw: Option<String>) -> Vec<String> {
    raw.map(|s| {
        s.split(',')
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

fn parse_num<T: std::str::FromStr + PartialOrd + std::fmt::Display>(
    name: &str,
    raw: Option<String>,
    default: T,
    min: T,
) -> anyhow::Result<T>
where
    T::Err: std::fmt::Display,
{
    match raw {
        None => Ok(default),
        Some(s) => {
            let v: T = s
                .trim()
                .parse()
                .map_err(|e| anyhow::anyhow!("{name} must be a positive integer: {e}"))?;
            if v < min {
                anyhow::bail!("{name} must be at least {min}");
            }
            Ok(v)
        }
    }
}

fn check_upstream_catalog(
    catalog: &kubeclaw_broker::Catalog,
    env: &OperationEnv,
    cfg: Option<&UpstreamConfig>,
) -> anyhow::Result<()> {
    let Some(e) = cfg else {
        return Ok(());
    };
    let entry = catalog
        .entries
        .iter()
        .find(|c| c.id == e.upstream)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{}={:?} names no entry of the broker catalog",
                env.upstream,
                e.upstream
            )
        })?;
    // A `Public` entry is refused too: a model-provider URL is operator-fixed (4.8).
    anyhow::ensure!(
        matches!(entry.destination, kubeclaw_broker::Destination::Host { .. }),
        "{}={:?} must name a Host catalog entry (not a Range, Public, Tunnel, Verify or Tcp entry)",
        env.upstream,
        e.upstream
    );
    // Not an error: an unauthenticated local provider is legitimate. But an operator who
    // forgot the credential sends every call upstream with no key at all.
    if entry.credential_ref.is_none() {
        tracing::warn!(
            upstream = %e.upstream,
            operation = env.name,
            "the {} upstream catalog entry has no credential_ref: calls are sent \
             to the provider unauthenticated (fine for a local provider, a mistake for a hosted one)",
            env.name
        );
    }
    Ok(())
}

impl GatewayConfig {
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let allowed_models = parse_models(get("KUBECLAW_GATEWAY_ALLOWED_MODELS"));
        Ok(GatewayConfig {
            allowed_models,
            max_tokens_cap: parse_num(
                "KUBECLAW_GATEWAY_MAX_TOKENS_CAP",
                get("KUBECLAW_GATEWAY_MAX_TOKENS_CAP"),
                8192u64,
                1,
            )?,
            max_nested_calls_per_turn: parse_num(
                "KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TURN",
                get("KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TURN"),
                32u32,
                1,
            )?,
            max_nested_calls_per_task: parse_num(
                "KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TASK",
                get("KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TASK"),
                256u32,
                1,
            )?,
            max_depth: parse_num(
                "KUBECLAW_GATEWAY_MAX_DEPTH",
                get("KUBECLAW_GATEWAY_MAX_DEPTH"),
                3u8,
                1,
            )?,
            identity_token_max_bytes: parse_num(
                "KUBECLAW_IDENTITY_TOKEN_MAX_BYTES",
                get("KUBECLAW_IDENTITY_TOKEN_MAX_BYTES"),
                crate::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
                1usize,
            )?,
            embeddings: upstream_from_lookup(&get, &EMBEDDINGS_ENV)?,
            chat: upstream_from_lookup(&get, &CHAT_ENV)?,
            run_scope: scope::ScopeMode::parse(get("KUBECLAW_GATEWAY_RUN_SCOPE"))?,
            max_pre_auth: permits::bounded(permits::MAX_PRE_AUTH_ENV, &get, permits::DEFAULT_MAX_PRE_AUTH)?,
            pools: permits::PoolConfig::from_lookup(&get)?,
            messages_server_tools: parse_models(get(MESSAGES_SERVER_TOOLS_ENV)),
            max_service_calls_per_minute: parse_num(
                "KUBECLAW_GATEWAY_MAX_SERVICE_CALLS_PER_MINUTE",
                get("KUBECLAW_GATEWAY_MAX_SERVICE_CALLS_PER_MINUTE"),
                3000u32,
                1,
            )?,
        })
    }

    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Startup check (spec §3.6): each configured operation's upstream must name a `Host` entry of
    /// the loaded broker catalog, or the operation could never work. A no-op for an operation that
    /// is not configured.
    pub fn check_catalog(&self, catalog: &kubeclaw_broker::Catalog) -> anyhow::Result<()> {
        check_upstream_catalog(catalog, &EMBEDDINGS_ENV, self.embeddings.as_ref())?;
        check_upstream_catalog(catalog, &CHAT_ENV, self.chat.as_ref())
    }

    /// One startup log line per operation naming its effective model allow-list and the variable it came from. Call it on the
    /// RAW config (before [`Self::with_default_model`]) so a defaulted `/v1/messages` list can say so. Each list gates only its
    /// own route.
    pub fn model_lines(&self, coordinator_model: &str) -> Vec<String> {
        const MESSAGES: &str = "KUBECLAW_GATEWAY_ALLOWED_MODELS";
        let effective = self.clone().with_default_model(coordinator_model).allowed_models;
        let source = if self.allowed_models.is_empty() {
            format!("{MESSAGES} unset: the coordinator model")
        } else {
            MESSAGES.to_string()
        };
        vec![
            format!("gateway /v1/messages allows models [{}] ({source})", effective.join(", ")),
            upstream_line(&CHAT_ENV, "/v1/chat/completions", self.chat.as_ref()),
            upstream_line(&EMBEDDINGS_ENV, "/v1/embeddings", self.embeddings.as_ref()),
        ]
    }

    /// The default allow-list is `[TurnDeps.model]` (spec §4.4).
    pub fn with_default_model(mut self, model: &str) -> Self {
        if self.allowed_models.is_empty() {
            self.allowed_models.push(model.to_string());
        }
        self
    }
}

/// C7: what the gateway asks the turn's approval gate about a nested call (docs/specs/2026-12-07-v2-tool-execution-hardening.md C7-1..C7-3).
#[derive(Debug, Clone)]
pub struct NestedPrompt {
    /// The live turn the delegation belongs to and its registered approval context (owner and conversation).
    pub turn_id: String,
    pub context: crate::turn::live::ApprovalContext,
    /// The qualified tool `<Y>__<raw>`, the callee `Y` and the caller (`claims.via`).
    pub tool: String,
    pub capability: String,
    pub caller: String,
    /// `approval::canonical_args` of the arguments as they would be dialled (after any guard rewrite).
    pub canon: String,
    /// The row's `reasons` (`approval_tools` and one `guard_ask` per asking guard).
    pub reasons: serde_json::Value,
    pub asked: Vec<(String, Option<String>)>,
    pub rewritten_by: Option<String>,
    /// The call's `invoke` resources (O3), `None` when they cannot be named.
    pub required: Option<Vec<String>>,
    /// The latest end of the wait: the delegation's expiry minus a margin.
    pub latest_end: tokio::time::Instant,
}

/// The approver's answer to a [`NestedPrompt`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestedVerdict {
    Proceed,
    /// The call is refused: `code` is the failure code (`approval_declined`, `invalid_call`, ...) and `text` the gate's refusal text.
    Refused { code: &'static str, text: String },
}

/// C7: prompts the user of a live turn for a nested gateway call and waits for the decision. The binary implements it over the turn's
/// `TurnDeps` (next to the agent launcher); the gateway holds it `Weak`.
#[async_trait::async_trait]
pub trait GatewayApprover: Send + Sync {
    async fn prompt(&self, prompt: NestedPrompt) -> NestedVerdict;
}

pub struct GatewayState {
    pub pool: PgPool,
    pub policy: Arc<dyn PolicyEngine + Send + Sync>,
    /// The signing keyring. The verifying snapshot below is built from it once at startup, so key rotation needs a
    /// restart and this field must not be reassigned.
    pub keyring: KeyRing,
    /// The verify-only view of `keyring`, built once: the unauthenticated registry and report routes verify a bearer
    /// on every request and must not rebuild the key map each time. `keyring` is fixed for the life of the state.
    pub(crate) verifying: kubeclaw_broker::VerifyingKeyRing,
    pub live_turns: Arc<LiveTurns>,
    pub config: GatewayConfig,
    pub upstream: Arc<UpstreamClient>,
    /// The client `/mcp tools/list` and `tools/call` dial capabilities with.
    pub capabilities: Arc<dyn CapabilityClient>,
    /// G6c: the capability health handle; `disabled()` unless `main` wires the live one.
    pub health: crate::capability::health::CapabilityHealth,
    /// Capability listings `/mcp tools/call` resolves its tool against (N1 step 7); 10 s, single-flight, bounded.
    pub listing_cache: Arc<listing::ListingCache>,
    /// The pre-auth pool: taken first on every route but agent runs, dropped once the route permit is taken. The broker's Job registry
    /// route and its own egress reports take their route pool directly after a local token check instead.
    pub(crate) pre_auth: Arc<Semaphore>,
    /// The route pools (C4), each with a per-`via` cap.
    pub(crate) pools: permits::PoolSet,
    pub(crate) completion_permits: Arc<Semaphore>,
    /// C9-1: completions in flight per `via` (`tasks::MAX_COMPLETIONS_PER_CALLER`), taken before the global permit.
    pub(crate) completion_per_caller: permits::ViaCounter,
    /// C9-1: output uploads in flight per task (`task_self::MAX_OUTPUT_UPLOADS_PER_TASK`), taken before the global permit.
    pub(crate) output_per_task: permits::ViaCounter,
    /// Output uploads in flight (`task_self::OUTPUT_PERMITS`); `try_acquire`d, never queued.
    pub(crate) output_permits: Arc<Semaphore>,
    /// The operator cap on one task's staged output (`KUBECLAW_TASK_OUTPUT_MAX_BYTES`).
    pub(crate) task_output_max_bytes: u64,
    pub(crate) probe_limiter: tasks::ProbeLimiter,
    /// One extension audit row per task per minute (keyed by task id).
    pub(crate) extend_audit_limiter: tasks::ProbeLimiter,
    /// C11 D9: one refusal audit row per (code, via, principal, resource) per window. Gateway-owned, not shared with registration's.
    pub(crate) audit_limiter: crate::registration::Limiter,
    pub(crate) body_read_timeout: std::time::Duration,
    pub(crate) mcp_deadline: std::time::Duration,
    /// How often a nested call polls its task's liveness (production 5 s).
    pub(crate) task_poll_interval: std::time::Duration,
    /// C10 D7: the in-flight `/mcp tools/call`s a `notifications/cancelled` can end.
    pub(crate) inflight: Arc<inflight::Inflight>,
    /// Whether a `/mcp` cancel that finds no local call is broadcast on `kc_mcp_cancel`: only when a peer can hear it.
    pub(crate) broadcast_cancel: bool,
    /// The workload-identity exchange's in-memory state (limiters, review cache, TokenReview client).
    pub exchange: exchange::ExchangeState,
    /// `POST /v1/egress-events` ingest rate limits (per principal, and per source for events without a principal).
    pub(crate) egress_limits: egress_events::EgressLimits,
    /// Spec 5.1: the broker origin (and catalog / policy) that the service URLs in an exchange response are rendered against.
    pub services: Arc<crate::secrets::resolve::ServiceContext>,
    /// The model prices gateway calls are costed with (production: the SAME `Arc` as `TurnDeps.usage`); no prices when unset.
    pub usage: Arc<crate::usage::UsageSettings>,
    /// D11: the in-flight reservations of LLM calls against usage budgets (single replica).
    pub reservations: Arc<crate::usage::Reservations>,
    /// The run file export service; `None` unless `KUBECLAW_EXPORTS` is true.
    pub(crate) exports: Option<Arc<crate::export::Exports>>,
    /// C17: the SAME `Arc` the turn loop registers the current message's not-yet-persisted attachments into.
    pub pending_attachments: Arc<crate::turn::live::PendingAttachments>,
    /// The SAME `Arc` as `BlobState.large_reads` (`MAX_LARGE_READS` permits): a fetch of a blob above `MAX_ATTACHMENT_BYTES` holds one.
    pub large_reads: Arc<Semaphore>,
    /// G6: the launcher behind `POST /v1/agent-runs`, set once at startup BEFORE the listener serves. `Weak`: the binary owns the launcher
    /// (which holds `TurnDeps`), so no `Arc` cycle can form through the gateway. Unset or dropped: the endpoint answers `Unavailable`.
    pub agents: std::sync::OnceLock<std::sync::Weak<dyn crate::turn::agent::launcher::AgentLauncher>>,
    /// C7: the approver a nested `/mcp` call in a user's live turn prompts through, set once at startup like `agents`. Unset or dropped: no
    /// prompt is possible and a gated nested call is refused as before.
    pub approver: std::sync::OnceLock<std::sync::Weak<dyn GatewayApprover>>,
    /// G7: the permit pool of `POST /v1/agent-runs`, separate from `permits` so long run requests cannot starve the run's own `/mcp` calls.
    pub(crate) agent_run_permits: agent_runs::AgentRunPermits,
    /// The waiter permits of `GET /v1/agent-runs/:id?wait=` (capability-started background runs).
    pub(crate) agent_run_waiters: permits::AgentRunWaiters,
    /// The activity hub a capability's task completion reports `task.settled` to, set once at startup; unset in tests (nothing reported).
    activity: std::sync::OnceLock<Arc<crate::activity::ActivityHub>>,
    /// The tool output rules a capability's task completion is filtered by, set once at startup; unset in tests (the empty handle).
    output_rules: std::sync::OnceLock<Arc<crate::output_rules::OutputRules>>,
    /// Active mode only (HA R10): the forwarder the forward step sends a call for a turn another replica owns through. Never set in
    /// single mode, where the forward step passes every request on.
    forwarder: std::sync::OnceLock<Arc<crate::forward::Forwarder>>,
    /// The turn control whose approval registry `POST /v1/peer/live-approvals` answers from, set once at startup; unset: that route
    /// answers no entries.
    turn_control: std::sync::OnceLock<Arc<crate::turn::control::TurnControl>>,
    /// `KUBECLAW_GATEWAY_SERVICE_GUARDS` (C8), read once at construction: whether a service-mode `/mcp` call runs the `on_tool_call` and `on_tool_result`
    /// guards (default on). Off: no guard is dialled for a service call and no `guard_hops_required`; the `guard_chain_too_deep` limit still applies.
    pub(crate) service_guards: bool,
    /// The `/v1/messages` upstream (entry and path), from the `anthropic` provider; set once at startup by `with_messages_route`.
    messages_route: crate::llm::upstream::UpstreamRoute,
    /// `KUBECLAW_FLOW_READER_SERVICE_ACCOUNT` (E3) as the TokenReview username `system:serviceaccount:<ns>:<sa>`: the one identity that may
    /// post `source: cni` to `/v1/egress-events`. `None`: CNI posting is off.
    pub(crate) flow_reader: Option<String>,
    /// D12: the service-mode call rate window per (`sub`, `via`), in memory (single replica).
    pub(crate) service_window: service_window::ServiceWindow,
    /// `KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`: the operator ceiling of a capability's per-tool call timeout (default 120 s).
    pub(crate) capability_tool_timeout_max: std::time::Duration,
}

impl GatewayState {
    /// Sets the forwarder once (active mode); a second call is ignored.
    pub fn set_forwarder(&self, forwarder: Arc<crate::forward::Forwarder>) {
        let _ = self.forwarder.set(forwarder);
    }

    /// The forwarder; `None` in single mode.
    pub fn forwarder(&self) -> Option<&Arc<crate::forward::Forwarder>> {
        self.forwarder.get()
    }

    /// Sets the turn control the peer live-approval route reads once; a second call is ignored.
    pub fn set_turn_control(&self, turn_control: Arc<crate::turn::control::TurnControl>) {
        let _ = self.turn_control.set(turn_control);
    }

    /// The turn control of this process, once wired (`None` before, and in tests that never set it).
    pub(crate) fn turn_control(&self) -> Option<&Arc<crate::turn::control::TurnControl>> {
        self.turn_control.get()
    }

    /// The approval registry of this process, as the peer live-approval route reads it.
    pub(crate) fn approvals(&self) -> Option<&crate::turn::approval::ApprovalRegistry> {
        self.turn_control.get().map(|t| t.approvals())
    }

    /// Sets the activity hub once; a second call is ignored.
    pub fn set_activity(&self, hub: Arc<crate::activity::ActivityHub>) {
        let _ = self.activity.set(hub);
    }

    pub(crate) fn activity(&self) -> Option<&Arc<crate::activity::ActivityHub>> {
        self.activity.get()
    }

    /// Sets the tool output rules once. A second call is a startup bug and panics: the first handle would silently stay in use.
    pub fn set_output_rules(&self, rules: Arc<crate::output_rules::OutputRules>) {
        assert!(self.output_rules.set(rules).is_ok(), "the gateway's tool output rules were already set");
    }

    /// The rules handle. Unset is a wiring bug: outside unit tests it is logged and every result is withheld (fail closed); the
    /// empty handle (no rules) is only for unit tests of this crate.
    pub(crate) fn output_rules(&self) -> Arc<crate::output_rules::OutputRules> {
        if let Some(rules) = self.output_rules.get() {
            return rules.clone();
        }
        #[cfg(test)]
        {
            crate::output_rules::OutputRules::empty()
        }
        #[cfg(not(test))]
        {
            static FAIL_CLOSED: std::sync::OnceLock<Arc<crate::output_rules::OutputRules>> = std::sync::OnceLock::new();
            tracing::error!("the gateway has no tool output rules handle (set_output_rules was never called: a startup wiring bug, or a test fixture that must call it); every result is withheld");
            FAIL_CLOSED.get_or_init(crate::output_rules::OutputRules::withhold_all).clone()
        }
    }

    /// Test accessor: the handle a capability's task completion is filtered by (the fail-closed handle when none was set).
    #[cfg(any(test, feature = "test-fakes"))]
    pub fn output_rules_handle(&self) -> Arc<crate::output_rules::OutputRules> {
        self.output_rules()
    }

    /// Sets the agent launcher once; a second call is an error (a startup bug, never silently replaced).
    pub fn set_agents(&self, launcher: std::sync::Weak<dyn crate::turn::agent::launcher::AgentLauncher>) -> anyhow::Result<()> {
        self.agents.set(launcher).map_err(|_| anyhow::anyhow!("the gateway's agent launcher was already set"))
    }

    /// The live launcher, or `None` when unset or dropped.
    pub fn agent_launcher(&self) -> Option<Arc<dyn crate::turn::agent::launcher::AgentLauncher>> {
        self.agents.get().and_then(std::sync::Weak::upgrade)
    }

    /// Sets the nested-call approver once; a second call is an error (a startup bug, never silently replaced).
    pub fn set_approver(&self, approver: std::sync::Weak<dyn GatewayApprover>) -> anyhow::Result<()> {
        self.approver.set(approver).map_err(|_| anyhow::anyhow!("the gateway's approver was already set"))
    }

    /// The live approver, or `None` when unset or dropped.
    pub fn approver(&self) -> Option<Arc<dyn GatewayApprover>> {
        self.approver.get().and_then(std::sync::Weak::upgrade)
    }

    /// Fails closed (spec §4.4): no `KeyRing` or no broker base URL means the
    /// listener must not start.
    pub fn try_new(
        pool: PgPool,
        policy: Arc<dyn PolicyEngine + Send + Sync>,
        keyring: Option<KeyRing>,
        live_turns: Arc<LiveTurns>,
        config: GatewayConfig,
        broker_base_url: &str,
    ) -> anyhow::Result<Self> {
        let keyring = keyring
            .ok_or_else(|| anyhow::anyhow!("the workload gateway requires a signing KeyRing"))?;
        if broker_base_url.trim().is_empty() {
            anyhow::bail!("the workload gateway requires a broker base URL");
        }
        let upstream = Arc::new(UpstreamClient::new(
            broker_base_url.to_string(),
            keyring.clone(),
        ));
        let service_guards = parse_service_guards(std::env::var(SERVICE_GUARDS_ENV).ok())?;
        if !service_guards {
            tracing::warn!("{SERVICE_GUARDS_ENV}=off: a service-mode /mcp call is NOT shown to the on_tool_call guards (the pre-C8 hole is open)");
        }
        let pre_auth = Arc::new(Semaphore::new(config.max_pre_auth));
        let pools = permits::PoolSet::new(&config.pools);
        let agent_run_waiters = permits::AgentRunWaiters::new(
            config.pools.run_waiters.total,
            config.pools.run_waiters.per_caller,
        );
        Ok(GatewayState {
            messages_route: crate::llm::routing_config::LlmRouting::default().gateway_messages_route(),
            pool,
            policy,
            verifying: keyring.verifying_only(),
            keyring,
            live_turns,
            config,
            upstream,
            capabilities: Arc::new(HttpMcpClient::new(
                crate::capability::CAPABILITY_CALL_TIMEOUT,
            )),
            health: crate::capability::health::CapabilityHealth::disabled(),
            listing_cache: Arc::new(listing::ListingCache::default()),
            pre_auth,
            pools,
            completion_permits: Arc::new(Semaphore::new(tasks::MAX_CONCURRENT_COMPLETIONS)),
            completion_per_caller: permits::ViaCounter::new(tasks::MAX_COMPLETIONS_PER_CALLER),
            output_per_task: permits::ViaCounter::new(task_self::MAX_OUTPUT_UPLOADS_PER_TASK),
            output_permits: Arc::new(Semaphore::new(task_self::OUTPUT_PERMITS)),
            task_output_max_bytes: crate::config::DEFAULT_TASK_OUTPUT_MAX_BYTES,
            probe_limiter: tasks::ProbeLimiter::default(),
            extend_audit_limiter: tasks::ProbeLimiter::default(),
            audit_limiter: crate::registration::Limiter::new(crate::registration::AUDIT_WINDOW, crate::registration::LIMITER_CAP),
            body_read_timeout: BODY_READ_TIMEOUT,
            mcp_deadline: MCP_REQUEST_DEADLINE,
            task_poll_interval: std::time::Duration::from_secs(5),
            inflight: Arc::default(),
            broadcast_cancel: false,
            exchange: exchange::ExchangeState::new(exchange::system_clock()),
            egress_limits: egress_events::EgressLimits::new(exchange::system_clock()),
            services: Arc::new(Default::default()),
            usage: Default::default(),
            reservations: Default::default(),
            exports: None,
            pending_attachments: Default::default(),
            large_reads: Arc::new(Semaphore::new(crate::blob::MAX_LARGE_READS)),
            agents: std::sync::OnceLock::new(),
            approver: std::sync::OnceLock::new(),
            agent_run_permits: agent_runs::AgentRunPermits::new(
                agent_runs::MAX_AGENT_RUN_REQUESTS,
                agent_runs::MAX_AGENT_RUN_REQUESTS_PER_CAPABILITY,
            ),
            agent_run_waiters,
            activity: std::sync::OnceLock::new(),
            output_rules: std::sync::OnceLock::new(),
            forwarder: std::sync::OnceLock::new(),
            turn_control: std::sync::OnceLock::new(),
            service_guards,
            flow_reader: crate::config::parse_flow_reader_service_account(std::env::var("KUBECLAW_FLOW_READER_SERVICE_ACCOUNT").ok().as_deref())?,
            service_window: service_window::ServiceWindow::new(exchange::system_clock()),
            capability_tool_timeout_max: std::time::Duration::from_secs(120),
        })
    }

    /// The `/v1/messages` upstream route (entry and path) the gateway forwards to.
    pub fn messages_route(&self) -> &crate::llm::upstream::UpstreamRoute {
        &self.messages_route
    }

    /// Sets the `/v1/messages` upstream route (see `LlmRouting::gateway_messages_route`).
    pub fn with_messages_route(mut self, route: crate::llm::upstream::UpstreamRoute) -> Self {
        self.messages_route = route;
        self
    }

    /// Test and startup override of the service-guard switch (production reads `KUBECLAW_GATEWAY_SERVICE_GUARDS` in `try_new`).
    pub fn with_service_guards(mut self, on: bool) -> Self {
        self.service_guards = on;
        self
    }

    /// E3: the flow reader's TokenReview username (production reads `KUBECLAW_FLOW_READER_SERVICE_ACCOUNT` in `try_new`); `None` leaves CNI posting off.
    pub fn with_flow_reader(mut self, username: Option<String>) -> Self {
        self.flow_reader = username;
        self
    }

    /// Wires the TokenReview client (production: `K8sTokenReviewer`). Without one the exchange route is a 404.
    pub fn with_token_reviewer(mut self, reviewer: Arc<dyn token_review::TokenReviewer>) -> Self {
        self.exchange.reviewer = Some(reviewer);
        self
    }

    /// G6b SD3: the catalog the exchange filters a manifest's credentials against (production: the one `main` loaded).
    pub fn with_catalog(mut self, catalog: Arc<kubeclaw_broker::Catalog>) -> Self {
        self.exchange.catalog = catalog;
        self
    }

    /// The pending-attachment registry (production: the SAME Arc as `TurnDeps.pending_attachments`). Without it a fresh, empty one
    /// is used, which never matches: a pending handle is then a plain 404.
    pub fn with_pending_attachments(mut self, pending: Arc<crate::turn::live::PendingAttachments>) -> Self {
        self.pending_attachments = pending;
        self
    }

    /// Sets the operator ceiling of a capability's per-tool call timeout (`KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`).
    pub fn with_capability_tool_timeout_max(mut self, d: std::time::Duration) -> Self {
        self.capability_tool_timeout_max = d;
        self
    }

    /// The operator ceiling of a capability's per-tool call timeout, as set by `with_capability_tool_timeout_max`.
    pub fn capability_tool_timeout_max(&self) -> std::time::Duration {
        self.capability_tool_timeout_max
    }

    /// The large-read semaphore (production: the SAME Arc as `BlobState.large_reads`, so both listeners share one bound).
    pub fn with_large_reads(mut self, large_reads: Arc<Semaphore>) -> Self {
        self.large_reads = large_reads;
        self
    }

    /// The service context (production: the one `main` builds for the turn loop).
    pub fn with_services(mut self, services: Arc<crate::secrets::resolve::ServiceContext>) -> Self {
        self.services = services;
        self
    }

    /// The run file export service (production: the one the turn loop holds).
    pub fn with_exports(mut self, exports: Option<Arc<crate::export::Exports>>) -> Self {
        self.exports = exports;
        self
    }

    /// The usage settings (production: the one `main` builds for the turn loop).
    pub fn with_usage(mut self, usage: Arc<crate::usage::UsageSettings>) -> Self {
        self.usage = usage;
        self
    }

    /// Test hook: the clock every exchange limiter reads (keeps the reviewer).
    pub fn with_exchange_clock(mut self, clock: exchange::Clock) -> Self {
        let (reviewer, timeout, catalog) = (
            self.exchange.reviewer.take(),
            self.exchange.review_timeout,
            self.exchange.catalog.clone(),
        );
        self.exchange = exchange::ExchangeState::new(clock);
        self.exchange.reviewer = reviewer;
        self.exchange.review_timeout = timeout; // order-independent with `with_review_timeout`
        self.exchange.catalog = catalog; // order-independent with `with_catalog`
        self
    }

    /// Test hook: the clock the egress-event ingest rate limits read.
    pub fn with_egress_clock(mut self, clock: exchange::Clock) -> Self {
        self.egress_limits = egress_events::EgressLimits::new(clock);
        self
    }

    /// Test hook (the production value is `exchange::TOKEN_REVIEW_TIMEOUT`).
    pub fn with_review_timeout(mut self, d: std::time::Duration) -> Self {
        self.exchange.review_timeout = d;
        self
    }

    /// Takes a pre-auth permit (try-acquire, never queued) and raises `kubeclaw_gateway_in_flight{pool="pre_auth"}` until it drops.
    /// Every route but agent runs takes it first and drops it once `take_route` has succeeded.
    pub(crate) fn take_pre_auth(&self) -> Result<permits::PreAuthPermit, Reason> {
        permits::PreAuthPermit::take(&self.pre_auth)
    }

    /// Takes a route-pool permit for the verified caller: `Mcp` becomes `McpNested` at delegation depth 2 or more, and the per-caller
    /// cap is keyed by `claims.via`.
    pub(crate) fn take_route(&self, pool: permits::Pool, claims: &DelegationClaims) -> Result<permits::RoutePermit, Reason> {
        self.take_route_via(pool, claims.depth, &claims.via)
    }

    /// `take_route` for a caller with no delegation claims (the workload exchange), keyed by `via` at depth 1.
    pub(crate) fn take_route_via(&self, pool: permits::Pool, depth: u8, via: &str) -> Result<permits::RoutePermit, Reason> {
        self.pools.take(pool.at_depth(depth), via).inspect_err(|r| {
            // debug, not warn: a 429 storm must not flood the log (the requests metric counts `concurrency_cap`).
            tracing::debug!(reason = r.code(), pool = pool.at_depth(depth).label(), "gateway request refused: pool or per-caller cap full");
        })
    }

    /// `take_route_via` that consumes the pre-auth permit: it is dropped once the route permit is held (or on the refusal's way out).
    pub(crate) fn promote(
        &self,
        pre_auth: permits::PreAuthPermit,
        pool: permits::Pool,
        via: &str,
    ) -> Result<permits::RoutePermit, Reason> {
        let route = self.take_route_via(pool, 1, via)?;
        drop(pre_auth);
        Ok(route)
    }

    /// Test hook: free pre-auth permits right now.
    #[doc(hidden)]
    pub fn pre_auth_available(&self) -> usize {
        self.pre_auth.available_permits()
    }

    /// Test hook: holds one permit of `pool` for `via` until the returned value is dropped; `None` when the pool or the cap is full.
    #[doc(hidden)]
    pub fn hold_route_permit(&self, pool: permits::Pool, via: &str) -> Option<Box<dyn std::any::Any + Send>> {
        self.take_route_via(pool, 1, via).ok().map(|p| Box::new(p) as Box<dyn std::any::Any + Send>)
    }

    /// Test hook: holds one pre-auth permit until the returned value is dropped; `None` when the pool is full.
    #[doc(hidden)]
    pub fn hold_pre_auth_permit(&self) -> Option<Box<dyn std::any::Any + Send>> {
        self.take_pre_auth().ok().map(|p| Box::new(p) as Box<dyn std::any::Any + Send>)
    }

    /// Test hook: free permits of a route pool right now.
    #[doc(hidden)]
    pub fn pool_available(&self, pool: permits::Pool) -> usize {
        self.pools.available(pool)
    }

    /// Replaces the capability client (default: `HttpMcpClient`, which `try_new` keeps for tests). `main` passes the
    /// ONE client built from `KUBECLAW_CAPABILITY_CA_BUNDLE`, shared with the turn loop (G6a, SD12).
    pub fn with_capabilities(mut self, c: Arc<dyn CapabilityClient>) -> Self {
        self.capabilities = c;
        self
    }

    /// G6c: the live capability health handle (production: the one `main` loaded and the prober feeds).
    pub fn with_health(mut self, health: crate::capability::health::CapabilityHealth) -> Self {
        self.health = health;
        self
    }

    /// Test hook (the production value is `BODY_READ_TIMEOUT`).
    pub fn with_body_read_timeout(mut self, d: std::time::Duration) -> Self {
        self.body_read_timeout = d;
        self
    }

    /// Test hook (the production value is `MCP_REQUEST_DEADLINE`).
    pub fn with_mcp_deadline(mut self, d: std::time::Duration) -> Self {
        self.mcp_deadline = d;
        self
    }

    /// Whether a cancel that finds no local call is sent to the other coordinators (set from the process mode at wiring).
    pub fn with_cancel_broadcast(mut self, on: bool) -> Self {
        self.broadcast_cancel = on;
        self
    }

    /// Starts the task that applies a peer's `kc_mcp_cancel` to this gateway's in-flight `/mcp` calls (HA R6).
    pub fn spawn_mcp_cancel_listener(&self, bus: &crate::signal_bus::SignalBus, shutdown: kubeclaw_broker::shutdown::Shutdown) {
        inflight::spawn_cancel_listener(self.inflight.clone(), bus, shutdown);
    }

    /// Test hook (the production value is 5 s).
    pub fn with_task_poll_interval(mut self, d: std::time::Duration) -> Self {
        self.task_poll_interval = d;
        self
    }

    /// Test hook (the production values are `PoolConfig::default()`).
    pub fn with_pools(mut self, cfg: permits::PoolConfig) -> Self {
        self.pools = permits::PoolSet::new(&cfg);
        self.config.pools = cfg;
        self
    }

    /// Test hook (the production value is `permits::DEFAULT_MAX_PRE_AUTH`).
    pub fn with_max_pre_auth(mut self, n: usize) -> Self {
        self.pre_auth = Arc::new(Semaphore::new(n));
        self.config.max_pre_auth = n;
        self
    }

    /// Test hook (the production value is `tasks::MAX_CONCURRENT_COMPLETIONS`).
    pub fn with_max_concurrent_completions(mut self, n: usize) -> Self {
        self.completion_permits = Arc::new(Semaphore::new(n));
        self
    }

    /// Test hook: free completion permits right now (a test waits until the server holds one).
    #[doc(hidden)]
    pub fn completion_permits_available(&self) -> usize {
        self.completion_permits.available_permits()
    }

    /// The operator cap on one task's staged output (production: `BackgroundConfig.task_output_max_bytes`, wired in `main`).
    pub fn with_task_output_max_bytes(mut self, n: u64) -> Self {
        self.task_output_max_bytes = n;
        self
    }

    /// Test hook (the fixed production value is `task_self::OUTPUT_PERMITS`).
    #[doc(hidden)]
    pub fn with_output_permits(mut self, n: usize) -> Self {
        self.output_permits = Arc::new(Semaphore::new(n));
        self
    }

    /// Test hook: free output permits right now.
    #[doc(hidden)]
    pub fn output_permits_available(&self) -> usize {
        self.output_permits.available_permits()
    }
}

/// §4.7 step 2: `x-api-key` (what the stock Anthropic SDK sends for `api_key`)
/// OR `x-kubeclaw-delegation`; both present and different -> 400.
pub(crate) fn extract_token(headers: &HeaderMap) -> Result<String, Reason> {
    let get = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    match (get("x-api-key"), get("x-kubeclaw-delegation")) {
        (Some(a), Some(b)) if a != b => Err(Reason::ConflictingCredentials),
        (Some(a), _) => Ok(a),
        (None, Some(b)) => Ok(b),
        (None, None) => Err(Reason::NoToken),
    }
}

/// Steps 2-3.
pub(crate) fn authenticate(
    state: &GatewayState,
    headers: &HeaderMap,
) -> Result<DelegationClaims, Reason> {
    authenticate_with_exp(state, headers).map(|(claims, _)| claims)
}

/// `authenticate`, also returning the verified token's `exp` (unix seconds).
pub(crate) fn authenticate_with_exp(
    state: &GatewayState,
    headers: &HeaderMap,
) -> Result<(DelegationClaims, i64), Reason> {
    let token = extract_token(headers)?;
    state.keyring.verify_delegation_with_exp(&token).map_err(|e| {
        // Debug-escaped (a `kid` is attacker-influenced); no token material in `e`.
        tracing::warn!(error = ?e, "gateway refused a delegation token");
        Reason::BadToken
    })
}

pub(crate) enum Target {
    Llm,
    Embeddings,
    Chat,
    Capability(String),
}

impl Target {
    pub(crate) fn resource(&self) -> String {
        match self {
            Target::Llm => "llm:messages".to_string(),
            Target::Embeddings => "llm:embeddings".to_string(),
            Target::Chat => "llm:chat".to_string(),
            Target::Capability(y) => format!("capability:{y}"),
        }
    }
}

/// What an endpoint needs after steps 4-9 (the log line's `sub`/`mode`/`via`).
pub(crate) struct Admitted {
    pub claims: DelegationClaims,
    pub via: String,
}

/// A refusal at steps 4-6 after a verified `sub` is never invisible: it writes
/// the same deny row `authorize()` would, carrying `via` (spec §4.7 step 7).
/// `via` is always `claims.via` from the verified token, never request input.
/// If the audit write itself fails the request still fails closed, but as
/// `Internal` (500): the refusal cannot be recorded, so it must not look like
/// an ordinary audited 4xx.
pub(crate) async fn refuse(
    state: &GatewayState,
    principal: PrincipalId,
    via: &str,
    resource: &str,
    reason: Reason,
    agent_run: Option<uuid::Uuid>,
) -> Reason {
    match write_refusal_row(state, principal, via, resource, reason.code(), agent_run).await {
        Ok(()) => reason,
        Err(e) => {
            tracing::error!(error = ?e, "writing a gateway refusal audit row failed; failing closed");
            Reason::Internal
        }
    }
}

/// The resource part of the limiter key is cut here; it goes last, after the bounded parts.
const AUDIT_KEY_RESOURCE_CHARS: usize = 120;

/// Writes one refusal row, at most once per (code, via, principal, resource) per window (C11 D9). A suppressed row counts in
/// `kubeclaw_gateway_audit_suppressed_total{reason}` and returns `Ok`. A failed write releases the slot, so the next refusal writes.
/// `policy.authorize` rows, approval rows and audit-mode notes are not rate-limited here.
pub(super) async fn write_refusal_row(
    state: &GatewayState,
    principal: PrincipalId,
    via: &str,
    resource: &str,
    code: &str,
    agent_run: Option<uuid::Uuid>,
) -> anyhow::Result<()> {
    let key = (!Reason::code_is_never_audit_limited(code)).then(|| {
        let tail: String = resource.chars().take(AUDIT_KEY_RESOURCE_CHARS).collect();
        crate::registration::limiter_key(code, via, &format!("{}|{tail}", principal.0))
    });
    if let Some(key) = &key {
        if !state.audit_limiter.allow(key, std::time::Instant::now()) {
            metrics::record_audit_suppressed(code);
            return Ok(());
        }
    }
    let written = kubeclaw_store::audit::write_gateway_refusal(&state.pool, principal.0, via, resource, code, agent_run).await;
    if written.is_err() {
        if let Some(key) = &key {
            state.audit_limiter.forget(key);
        }
    }
    written
}

/// The subagent run a verified Turn-mode delegation was minted inside (lineage only). Any other mode yields `None`: the claim
/// is shape-guarded to Turn mode, and this keeps Service/Task audit rows free of a run id regardless.
pub(crate) fn run_of(claims: &DelegationClaims) -> Option<uuid::Uuid> {
    if claims.mode != DelegationMode::Turn {
        return None;
    }
    claims.agent_run.as_deref().and_then(|r| uuid::Uuid::parse_str(r).ok())
}

/// The task id of a verified task-mode token (`admit_session` has already refused a malformed one).
fn task_id_of(claims: &DelegationClaims) -> Option<kubeclaw_store::task::TaskId> {
    claims
        .task_id
        .as_deref()
        .and_then(|t| uuid::Uuid::parse_str(t).ok())
        .map(kubeclaw_store::task::TaskId)
}

fn internal(what: &'static str) -> impl Fn(anyhow::Error) -> Reason {
    move |e| {
        tracing::error!(error = ?e, "{what}");
        Reason::Internal
    }
}

/// The signed claims must agree with the LIVE row. At depth 1 `via` is the task's own party: the CAPABILITY for a
/// capability row, the TOOL for a job row (`via_label`); a nested child token (depth > 1) carries the CALLEE's `via`
/// (G5b R15) and is exempt. Pure: no database.
pub(crate) fn task_claims_consistent(
    task: &kubeclaw_store::task::RunningTask,
    principal: PrincipalId,
    claims: &DelegationClaims,
) -> bool {
    task.principal == principal
        && Some(task.channel_instance.as_str()) == claims.channel_instance.as_deref()
        && (claims.depth != 1
            || claims.via == kubeclaw_store::task::via_label(&task.source, &task.capability))
}

/// C9-2: the delegated user must still be `active`; otherwise `403 principal_disabled`, audited like every admission refusal.
async fn require_active_principal(
    state: &GatewayState,
    principal: PrincipalId,
    via: &str,
    audit_resource: &str,
    claims: &DelegationClaims,
) -> Result<(), Reason> {
    let active = kubeclaw_store::task::principal_is_active(&state.pool, principal)
        .await
        .map_err(internal("gateway principal check failed"))?;
    if active {
        return Ok(());
    }
    Err(refuse(state, principal, via, audit_resource, Reason::PrincipalDisabled, run_of(claims)).await)
}

/// A turn-mode delegation is accepted only while the call it was minted for is in flight under its live turn: otherwise `401
/// call_ended`, audited, logged and counted. A token with no `cid` never gets here (verification refuses it).
async fn require_call_in_flight(
    state: &GatewayState,
    principal: PrincipalId,
    via: &str,
    audit_resource: &str,
    claims: &DelegationClaims,
) -> Result<(), Reason> {
    let turn_id = claims.turn_id.as_deref().unwrap_or_default();
    if claims.cid.as_deref().is_some_and(|cid| state.live_turns.call_in_flight(turn_id, cid)) {
        return Ok(());
    }
    tracing::info!(turn_id, reason = "call_ended", "gateway call refused: the call is not in flight");
    metrics::record_delegation_refused("call_ended");
    Err(refuse(state, principal, via, audit_resource, Reason::CallEnded, run_of(claims)).await)
}

/// Steps 4-5: depth and the mode check. Split from steps 6-9 because `/mcp`'s
/// target-less methods (`initialize`, `ping`, `notifications/*`) stop here and
/// `tools/list` runs steps 6-7 once per listed capability. `audit_resource` is
/// the resource named in a refusal's audit row. `needs_child_depth` is true for
/// `/mcp tools/call` (the callee's token will be `depth + 1`).
pub(crate) async fn admit_session(
    state: &GatewayState,
    claims: &DelegationClaims,
    audit_resource: &str,
    needs_child_depth: bool,
) -> Result<(PrincipalId, Option<ChannelInstanceId>), Reason> {
    let principal = uuid::Uuid::parse_str(&claims.sub)
        .map(PrincipalId)
        .map_err(|_| Reason::BadToken)?;
    let via = claims.via.clone();
    let channel = match claims.mode {
        DelegationMode::Turn | DelegationMode::Task => {
            claims.channel_instance.clone().map(ChannelInstanceId)
        }
        DelegationMode::Service => None,
    };

    // Step 4: depth.
    let too_deep = claims.depth > state.config.max_depth
        || (needs_child_depth && claims.depth >= state.config.max_depth);
    if too_deep {
        return Err(refuse(
            state,
            principal,
            &via,
            audit_resource,
            Reason::DepthExceeded,
            run_of(claims),
        )
        .await);
    }

    // Step 5: mode check.
    match claims.mode {
        DelegationMode::Turn => {
            let turn_id = claims.turn_id.as_deref().unwrap_or_default();
            // The claim's epoch is the execution the token was minted under (S3-1): a token of a cut earlier attempt of a resumed turn
            // is refused like an ended turn's.
            // HA-D11 rule 0b: owner admission. A fenced turn, or a stale lease clock, refuses like an ended turn (R10 maps it to 421).
            if state.live_turns.admit(turn_id, claims.epoch) != crate::turn::live::Admission::Admitted {
                return Err(
                    refuse(state, principal, &via, audit_resource, Reason::TurnEnded, run_of(claims)).await,
                );
            }
            require_call_in_flight(state, principal, &via, audit_resource, claims).await?;
            // C9-2: a disabled user's live turn stops on its next gateway request.
            require_active_principal(state, principal, &via, audit_resource, claims).await?;
        }
        DelegationMode::Task => {
            // The LIVE row is the authority (spec §8.2): running AND not past its deadline. A database
            // failure is Internal, never "ended" and never "running".
            let task_id = task_id_of(claims).ok_or(Reason::BadToken)?;
            let live = kubeclaw_store::task::running_task(&state.pool, task_id)
                .await
                .map_err(internal("gateway task mode check failed"))?;
            let Some(task) = live else {
                return Err(
                    refuse(state, principal, &via, audit_resource, Reason::TaskEnded, run_of(claims)).await,
                );
            };
            // Defence in depth: the signed claims must agree with the row (see `task_claims_consistent`).
            if !task_claims_consistent(&task, principal, claims) {
                return Err(refuse(state, principal, &via, audit_resource, Reason::BadToken, run_of(claims)).await);
            }
            if task.source == "agent" {
                // A subagent run has no service principal and no task delegation: task-mode tokens are NEVER minted for it (its run uses
                // turn mode through its own registered turn id, spec Q8, Q22 and N7). A token that claims one is forged or stale.
                return Err(refuse(state, principal, &via, audit_resource, Reason::BadToken, run_of(claims)).await);
            }
            // The ORIGINAL (delegated) principal must be active for every task source (C9-2).
            require_active_principal(state, principal, &via, audit_resource, claims).await?;
            if task.source == "job" {
                // G5c: a job task has no service principal and no epoch; the authority is the row (checked above),
                // the live tool manifest (re-read by `admit_target`) and the principal check above.
                // NEVER `svc:<name>`: a tool and a capability may share a name (round-3 (e)).
            } else {
                // The capability's SERVICE principal must still be active and its epoch current (the task token carries
                // the epoch it was minted under): disabling or rotating `svc:<capability>` stops its outstanding task
                // delegations at once. Absent is refused (fail closed). The row's capability, not `via`, names it
                // (a nested child token carries the callee's `via`).
                let svc =
                    kubeclaw_store::task::service_principal_state(&state.pool, &task.capability)
                        .await
                        .map_err(internal("gateway task service principal check failed"))?;
                match svc {
                    Some((status, epoch)) if status == "active" => {
                        if claims.epoch.unwrap_or(-1) < epoch {
                            return Err(refuse(
                                state,
                                principal,
                                &via,
                                audit_resource,
                                Reason::TokenRevoked,
                                run_of(claims),
                            )
                            .await);
                        }
                    }
                    _ => {
                        return Err(refuse(
                            state,
                            principal,
                            &via,
                            audit_resource,
                            Reason::PrincipalDisabled,
                            run_of(claims),
                        )
                        .await)
                    }
                }
            }
        }
        DelegationMode::Service => {
            let row: Option<(String, String, i32)> =
                kubeclaw_store::rbac::user_kind_status_token_epoch(&state.pool, principal.0)
                    .await
                    .map_err(|e| internal("gateway mode check failed")(e.into()))?;
            let Some((kind, status, token_epoch)) = row else {
                return Err(
                    refuse(state, principal, &via, audit_resource, Reason::WrongKind, run_of(claims)).await,
                );
            };
            if kind != "service" {
                return Err(
                    refuse(state, principal, &via, audit_resource, Reason::WrongKind, run_of(claims)).await,
                );
            }
            if status != "active" {
                return Err(refuse(
                    state,
                    principal,
                    &via,
                    audit_resource,
                    Reason::PrincipalDisabled,
                    run_of(claims),
                )
                .await);
            }
            if claims.epoch.unwrap_or(-1) < token_epoch {
                return Err(
                    refuse(state, principal, &via, audit_resource, Reason::TokenRevoked, run_of(claims)).await,
                );
            }
        }
    }
    Ok((principal, channel))
}

/// The LIVE `uses` of the workload a delegation names in `via` (`tool:<name>` / `capability:<name>`); `None` = not registered.
/// No snapshot rides in the token: a manifest edit applies to the next request.
pub(crate) async fn live_uses(
    state: &GatewayState,
    via: &str,
) -> anyhow::Result<Option<kubeclaw_store::registry::Uses>> {
    match via.split_once(':') {
        Some(("tool", name)) => Ok(registry::get_tool(&state.pool, name).await?.map(|m| m.uses)),
        Some(("capability", name)) => Ok(registry::get_capability(&state.pool, name).await?.map(|m| m.uses)),
        _ => Ok(None),
    }
}

/// The check and charge phases in one call: `admit_target_check`, then `admit_target_charge`. `charge` is `None` for requests that stop after the check
/// (`/mcp` `tools/list`).
pub(crate) async fn admit_target(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    channel: &Option<ChannelInstanceId>,
    target: &Target,
    charge: Option<QuotaKind>,
) -> Result<(), Reason> {
    admit_target_check(state, claims, principal, channel, target).await?;
    admit_target_charge(state, claims, principal, channel, charge).await
}

/// The refusal of a tool its capability gates behind /approve (or a guard asked to hold): a workload has no human to ask (spec 4.7).
/// Writes the `workload_call` approval audit row for `tool` (the qualified name); if the row cannot be written the refusal still stands.
pub(crate) async fn refuse_approval_required(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    tool: &str,
) -> Reason {
    if let Err(e) = kubeclaw_store::audit::insert_approval_audit(
        &state.pool,
        principal.0,
        tool,
        "workload_call",
        Some(mcp::gateway_guard_ids(claims).audit_id.as_str()).filter(|id| !id.is_empty()),
        &claims.via,
        // D15: a gateway call has no model, so no rationale.
        None,
        run_of(claims),
    )
    .await
    {
        tracing::error!(error = ?e, "writing the approval refusal audit row failed; refusing anyway");
    }
    Reason::ApprovalRequired
}

/// The check phase, N1 step 4 (docs/specs/2026-12-07-v2-tool-execution-hardening.md): declared, target known, `authorize` and the
/// task-mode audit row. Spends nothing: no nested budget, no quota.
pub(crate) async fn admit_target_check(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    channel: &Option<ChannelInstanceId>,
    target: &Target,
) -> Result<(), Reason> {
    let resource = target.resource();
    let via = claims.via.clone();

    // Step 6: the declared check, against the LIVE manifest of `via` (no snapshot in the token).
    let uses = live_uses(state, &via).await.map_err(internal("gateway manifest read failed"))?;
    let Some(uses) = uses else {
        return Err(refuse(state, principal, &via, &resource, Reason::ViaUnknown, run_of(claims)).await);
    };
    let declared = match target {
        Target::Llm => uses.llm,
        Target::Embeddings => uses.embeddings,
        Target::Chat => uses.chat,
        Target::Capability(y) => uses.capabilities.iter().any(|c| c == y),
    };
    if !declared {
        return Err(refuse(state, principal, &via, &resource, Reason::NotDeclared, run_of(claims)).await);
    }

    // A declared capability that has since been deleted (spec §4.2, C5).
    if let Target::Capability(y) = target {
        let known = registry::get_capability(&state.pool, y)
            .await
            .map_err(internal("gateway target lookup failed"))?;
        if known.is_none() {
            return Err(refuse(state, principal, &via, &resource, Reason::TargetUnknown, run_of(claims)).await);
        }
    }

    // Step 7: authorize (audits allow AND deny, with `via`; turn mode passes the channel ceiling).
    let decision = state
        .policy
        .authorize(&AuthzRequest {
            principal,
            verb: Verb::Invoke,
            resource: ResourceRef(resource.clone()),
            channel: channel.clone(),
            via: Some(via.clone()),
            rationale: None,
            agent_run: run_of(claims),
        })
        .await
        .map_err(internal("gateway authorize failed"))?;
    if !matches!(decision, Decision::Allow) {
        return Err(Reason::NotPermitted);
    }

    // R9: an admitted task-mode call is audited under the task resource (`authorize()` has no task context).
    if claims.mode == DelegationMode::Task {
        if let Some(task_id) = task_id_of(claims) {
            if let Err(e) = kubeclaw_store::audit::insert_audit(
                &state.pool,
                principal.0,
                "invoke",
                &format!("task:{}", task_id.0),
                "allow",
                &format!("task-mode call to {resource}"),
                Some(&via),
            )
            .await
            {
                tracing::warn!(error = ?e, "writing a task-mode audit row failed");
            }
        }
    }
    Ok(())
}

/// The nested-call limit that applies to a task: the capability's `uses.nested_calls_per_task` narrowing the deployment value.
pub(crate) fn effective_nested_cap(member: Option<u32>, deployment: u32) -> u32 {
    member.map_or(deployment, |m| m.max(1).min(deployment))
}

/// The effective nested-call limit of a task, read once per call from its capability's manifest. A store error is an error, never
/// the deployment value.
pub(crate) async fn task_nested_cap(state: &GatewayState, task_id: kubeclaw_store::task::TaskId) -> Result<u32, Reason> {
    let member = kubeclaw_store::task::nested_cap_member(&state.pool, task_id)
        .await
        .map_err(internal("gateway nested cap read failed"))?;
    Ok(effective_nested_cap(member, state.config.max_nested_calls_per_task))
}

/// The charge phase, N1 step 8: the per-turn or per-task nested budget, then the quota for `charge`. A `None` charge spends nothing.
/// The 8-then-9 order is deliberate (spec §4.7): a quota-refused call has already consumed nested budget, and its `allow` audit row
/// from step 7 means "authorized", not "served".
pub(crate) async fn admit_target_charge(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    channel: &Option<ChannelInstanceId>,
    charge: Option<QuotaKind>,
) -> Result<(), Reason> {
    // Step 8: per-turn nested budget (turn mode), shared across LLM and /mcp calls.
    if claims.mode == DelegationMode::Turn && charge.is_some() {
        let turn_id = claims.turn_id.as_deref().unwrap_or_default();
        let max = state.config.max_nested_calls_per_turn;
        let outcome = state.live_turns.consume_budget(turn_id, max);
        match outcome {
            BudgetOutcome::Allowed { .. } => {}
            BudgetOutcome::Exceeded => return Err(Reason::BudgetExceeded),
            BudgetOutcome::NotLive => return Err(Reason::TurnEnded),
        }
    }

    // Step 8 for a task: the per-task counter is a database statement that is also the liveness check (R16).
    if claims.mode == DelegationMode::Task && charge.is_some() {
        let task_id = task_id_of(claims).ok_or(Reason::BadToken)?;
        let cap = task_nested_cap(state, task_id).await?;
        match kubeclaw_store::task::consume_task_budget(&state.pool, task_id, cap)
        .await
        .map_err(internal("gateway task budget failed"))?
        {
            kubeclaw_store::task::TaskBudget::Allowed { .. } => {}
            kubeclaw_store::task::TaskBudget::Exceeded => return Err(Reason::TaskBudgetExceeded),
            kubeclaw_store::task::TaskBudget::NotRunning => return Err(Reason::TaskEnded),
        }
    }

    // D12: a service-mode call counts in the (`sub`, `via`) window, before the quota. A refused call counts nothing.
    if claims.mode == DelegationMode::Service && charge.is_some() {
        if let Err(retry_after_secs) = state.service_window.admit(
            &claims.sub,
            &claims.via,
            state.config.max_service_calls_per_minute,
        ) {
            return Err(Reason::ServiceBudgetExceeded { retry_after_secs });
        }
    }

    // Step 9: quota. LLM calls charge the principal AND (turn mode) the channel;
    // `/mcp tools/call` charges `tool_invocation` against `sub` only.
    if let Some(kind) = charge {
        let ch = if kind.charges_channel() {
            channel.as_ref().map(|c| c.0.as_str())
        } else {
            None
        };
        let decision = quota::check_and_consume(&state.pool, &principal, ch, kind).await;
        match decision.map_err(internal("gateway quota check failed"))? {
            QuotaDecision::Allow => {}
            QuotaDecision::Exceeded { retry_after_secs } => {
                return Err(Reason::QuotaExceeded { retry_after_secs })
            }
            QuotaDecision::AnonymousDenied => return Err(Reason::AnonymousDenied),
        }
    }
    Ok(())
}

/// C10 D4: what `admit_target_charge` would answer for `charge` right now, without taking anything (a pinned tool's re-list runs
/// before the charge, so a call the charge would refuse must not reach it). The same reasons, in the same order: the turn budget (a
/// turn that is not live is `TurnEnded`), the task budget, then the quota. Racy by design: the real charge stays atomic, and this only
/// lowers the rate of listing dials a refused caller can force.
pub(crate) async fn precheck_target_charge(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    channel: &Option<ChannelInstanceId>,
    charge: QuotaKind,
) -> Result<(), Reason> {
    if claims.mode == DelegationMode::Turn {
        let used = state.live_turns.nested_calls(claims.turn_id.as_deref().unwrap_or_default());
        match used {
            None => return Err(Reason::TurnEnded),
            Some(n) if n >= state.config.max_nested_calls_per_turn => return Err(Reason::BudgetExceeded),
            Some(_) => {}
        }
    }
    if claims.mode == DelegationMode::Task {
        let task_id = task_id_of(claims).ok_or(Reason::BadToken)?;
        let cap = task_nested_cap(state, task_id).await?;
        match kubeclaw_store::task::task_budget_remaining(&state.pool, task_id, cap)
            .await
            .map_err(internal("gateway task budget read failed"))?
        {
            kubeclaw_store::task::TaskBudget::Allowed { .. } => {}
            kubeclaw_store::task::TaskBudget::Exceeded => return Err(Reason::TaskBudgetExceeded),
            kubeclaw_store::task::TaskBudget::NotRunning => return Err(Reason::TaskEnded),
        }
    }
    if claims.mode == DelegationMode::Service {
        if let Err(retry_after_secs) =
            state.service_window.check(&claims.sub, &claims.via, state.config.max_service_calls_per_minute)
        {
            return Err(Reason::ServiceBudgetExceeded { retry_after_secs });
        }
    }
    let ch = if charge.charges_channel() { channel.as_ref().map(|c| c.0.as_str()) } else { None };
    match quota::would_allow(&state.pool, &principal, ch, charge).await.map_err(internal("gateway quota read failed"))? {
        QuotaDecision::Allow => Ok(()),
        QuotaDecision::Exceeded { retry_after_secs } => Err(Reason::QuotaExceeded { retry_after_secs }),
        QuotaDecision::AnonymousDenied => Err(Reason::AnonymousDenied),
    }
}

/// Steps 4-9 in one call (what `/v1/messages` uses).
pub(crate) async fn admit(
    state: &GatewayState,
    claims: DelegationClaims,
    target: Target,
    charge: Option<QuotaKind>,
    needs_child_depth: bool,
) -> Result<Admitted, Reason> {
    let (principal, channel) =
        admit_session(state, &claims, &target.resource(), needs_child_depth).await?;
    admit_target(state, &claims, principal, &channel, &target, charge).await?;
    let via = claims.via.clone();
    Ok(Admitted { claims, via })
}
/// The gateway listener's own `/healthz` (workload-facing, not a kubelet probe): a constant `ok`, deliberately NOT `net::healthz_router`,
/// so a dead coordinator loop never fails the workload gateway's probe.
async fn healthz() -> &'static str {
    "ok"
}
async fn not_found() -> Response {
    Reason::NotFound.into_response()
}
async fn method_not_allowed() -> Response {
    Reason::MethodNotAllowed.into_response()
}
/// The peer route's other methods: the route does not exist without a forwarder (single mode keeps answering 404).
async fn peer_method_fallback(axum::extract::State(state): axum::extract::State<Arc<GatewayState>>) -> Response {
    if state.forwarder().is_none() {
        return Reason::NotFound.into_response();
    }
    Reason::MethodNotAllowed.into_response()
}

/// Routes exactly `POST /v1/messages`, `POST /v1/embeddings`, `POST /v1/chat/completions`,
/// `GET /healthz`, `POST /mcp`, `POST /v1/agent-runs` (a background start), `GET /v1/agent-runs`, `GET /v1/agent-runs/:id`,
/// `POST /v1/agent-runs/:id/cancel` (the read, list and cancel routes of capability-started runs), `POST /v1/notices` (a capability's notice for a user who switched it on), `POST /v1/tasks/:external_id/complete` and
/// `POST /v1/tasks/:external_id/delegation`, `POST /v1/tasks/:external_id/export-token` (a file retrieval token for its own task's
/// exports), `POST /v1/tasks/:external_id/progress`, `GET /v1/tasks` (a capability's list of its own tasks), `GET /v1/tasks/:external_id` (a capability's read of its own task), `POST /v1/tasks/:external_id/extend` (it moves the deadline of its own running task later), `POST /v1/tasks/:external_id/cancel` (it ends its own running task as cancelled), `POST /v1/egress-events` (the broker's egress reports), the Job-side routes
/// `POST /v1/tasks/self/progress`, `POST /v1/tasks/self/output` and `POST /v1/tasks/self/output/finish`
/// (keyed by the delegation's own task id; the static `self` segment wins for these three paths only: matchit
/// backtracks to `:external_id` for `/v1/tasks/self/complete`, `/self/delegation` and `/self/cancel`. `self` is still a reserved
/// external id, because a capability task named `self` could never report progress through
/// `/v1/tasks/self/progress`), and
/// `GET /v1/attachments/:handle`, `GET /v1/exports`, `GET /v1/exports/:id` and `DELETE /v1/exports/:id` (a capability's exports, with a
/// file retrieval token, not a delegation), and `POST /v1/service-token` (the workload-identity exchange of a
/// ServiceAccount token for a service delegation; it is NOT behind `authenticate`);
/// anything else is a 404/405 in the Anthropic error shape. `GET /v1/broker/jobs/:jid` and `POST /v1/egress-events` check the broker's
/// own token before taking any permit and then take the `broker_jobs` and `egress` pools directly.
pub fn router(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route(
            "/v1/messages",
            post(operation::handler::<messages::Messages>).fallback(method_not_allowed),
        )
        .route(
            "/v1/embeddings",
            post(operation::handler::<embeddings::Embeddings>).fallback(method_not_allowed),
        )
        .route(
            "/v1/chat/completions",
            post(operation::handler::<chat::Chat>).fallback(method_not_allowed),
        )
        .route("/mcp", post(mcp::handler).fallback(method_not_allowed))
        .route(
            "/v1/agent-runs",
            post(agent_runs::handler)
                .get(agent_runs_bg::list_handler)
                .fallback(method_not_allowed),
        )
        .route(
            "/v1/agent-runs/:id",
            get(agent_runs_bg::get_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/agent-runs/:id/cancel",
            post(agent_runs_bg::cancel_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/notices",
            post(notices::notices_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/tasks",
            get(task_state::list_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/tasks/:external_id",
            get(task_state::get_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/tasks/:external_id/complete",
            post(tasks::complete_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/tasks/:external_id/delegation",
            post(tasks::delegation_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/tasks/:external_id/export-token",
            post(export_token::handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/tasks/:external_id/progress",
            post(tasks::progress_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/tasks/:external_id/extend",
            post(task_state::extend_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/tasks/:external_id/cancel",
            post(task_state::cancel_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/tasks/self/progress",
            post(task_self::progress_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/tasks/self/output",
            post(task_self::output_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/tasks/self/output/finish",
            post(task_self::finish_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/exports",
            get(exports::list_handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/exports/:id",
            get(exports::get_handler)
                .delete(exports::delete_handler)
                .fallback(method_not_allowed),
        )
        .route(
            "/v1/attachments/:handle",
            get(attachments::handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/broker/jobs/:jid",
            get(broker_jobs::handler).fallback(method_not_allowed),
        )
        .route(
            "/v1/egress-events",
            post(egress_events::handler).fallback(method_not_allowed),
        )
        .route(
            crate::forward::LIVE_APPROVALS_PATH,
            post(peer_routes::live_approvals).fallback(peer_method_fallback),
        )
        .route(
            "/v1/service-token",
            post(exchange::handler).fallback(method_not_allowed),
        )
        .route("/healthz", get(healthz).fallback(method_not_allowed))
        .fallback(not_found)
        .layer(axum::middleware::from_fn_with_state(state.clone(), forward_step::layer))
        .layer(axum::middleware::from_fn(metrics::middleware))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_nested_cap_is_the_minimum() {
        assert_eq!(effective_nested_cap(None, 256), 256);
        assert_eq!(effective_nested_cap(Some(2), 256), 2);
        assert_eq!(effective_nested_cap(Some(256), 256), 256);
        assert_eq!(effective_nested_cap(Some(1000), 3), 3);
        assert_eq!(effective_nested_cap(Some(0), 3), 1, "a stored zero never refuses every call");
    }

    #[test]
    fn the_service_guard_switch_defaults_on_and_rejects_noise() {
        assert!(parse_service_guards(None).unwrap());
        assert!(parse_service_guards(Some("on".into())).unwrap());
        assert!(!parse_service_guards(Some(" off ".into())).unwrap());
        assert!(parse_service_guards(Some("maybe".into())).is_err());
    }

    #[test]
    fn the_mcp_request_deadline_is_the_call_timeout_plus_five_seconds_plus_two_listings() {
        assert_eq!(MCP_REQUEST_DEADLINE, std::time::Duration::from_secs(133));
        assert_eq!(
            MCP_REQUEST_DEADLINE,
            crate::capability::CAPABILITY_CALL_TIMEOUT
                + std::time::Duration::from_secs(5)
                + 2 * crate::capability::mcp::LIST_TOOLS_DEADLINE
        );
    }

    fn hdrs(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    fn entry(id: &str) -> kubeclaw_broker::CatalogEntry {
        kubeclaw_broker::CatalogEntry {
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination: kubeclaw_broker::Destination::Host {
                host: "api.example.com".into(),
                port: 443,
            },
            scheme: Default::default(),
            position: kubeclaw_broker::CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        }
    }

    async fn bare_state() -> GatewayState {
        let pool = sqlx::PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/none").unwrap();
        GatewayState::try_new(
            pool.clone(),
            Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool)),
            Some(KeyRing::generate("k1")),
            Arc::new(crate::turn::live::LiveTurns::default()),
            GatewayConfig::from_lookup(|_| None)
                .unwrap()
                .with_default_model("m"),
            "http://127.0.0.1:1",
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_store_error_reading_the_cap_is_internal_not_a_larger_cap() {
        let pool = sqlx::PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/none").unwrap();
        pool.close().await;
        let state = GatewayState::try_new(
            pool.clone(),
            Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool)),
            Some(KeyRing::generate("k1")),
            Arc::new(crate::turn::live::LiveTurns::default()),
            GatewayConfig::from_lookup(|_| None).unwrap().with_default_model("m"),
            "http://127.0.0.1:1",
        )
        .unwrap();
        let got = task_nested_cap(&state, kubeclaw_store::task::TaskId(uuid::Uuid::new_v4())).await;
        assert!(matches!(got, Err(Reason::Internal)), "{got:?}");
    }

    #[tokio::test]
    async fn every_route_records_one_request_outcome() {
        use tower::ServiceExt;
        let series = |route: &str, outcome: &str| {
            let mut t = String::new();
            metrics::render(&mut t);
            let key = format!("kubeclaw_gateway_requests_total{{route=\"{route}\",outcome=\"{outcome}\"}} ");
            t.lines().find_map(|l| l.strip_prefix(key.as_str())).map_or(0.0, |v| v.parse::<f64>().unwrap())
        };
        let app = router(Arc::new(bare_state().await));
        for (route, method, path) in [
            ("mcp", "POST", "/mcp"),
            ("messages", "POST", "/v1/messages"),
            ("chat", "POST", "/v1/chat/completions"),
            ("embeddings", "POST", "/v1/embeddings"),
            ("attachments", "GET", "/v1/attachments/h"),
            ("tasks", "POST", "/v1/tasks/t1/complete"),
            ("notices", "POST", "/v1/notices"),
            ("tasks", "GET", "/v1/tasks"),
            ("tasks", "GET", "/v1/tasks/t1"),
            ("tasks", "POST", "/v1/tasks/t1/extend"),
            ("tasks", "POST", "/v1/tasks/t1/cancel"),
            ("task_self", "POST", "/v1/tasks/self/progress"),
            ("agent_runs", "POST", "/v1/agent-runs"),
            ("agent_runs", "GET", "/v1/agent-runs"),
            ("agent_runs", "POST", "/v1/agent-runs/x/cancel"),
        ] {
            let req = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("x-api-key", "not-a-token")
                .body(axum::body::Body::from("{}"))
                .unwrap();
            // An operation nobody configured answers before authentication (spec R8).
            let outcome = if matches!(route, "chat" | "embeddings") { "operation_not_configured" } else { "invalid_token" };
            let before = series(route, outcome);
            let resp = app.clone().oneshot(req).await.unwrap();
            assert!(resp.status().is_client_error(), "{path}: {}", resp.status());
            assert!(series(route, outcome) >= before + 1.0, "{route}: one {outcome} outcome");
        }
        // The exchange route has no bearer token: whatever it answers is recorded once under its own label.
        let total = |route: &str| {
            let mut t = String::new();
            metrics::render(&mut t);
            let key = format!("kubeclaw_gateway_request_seconds_count{{route=\"{route}\"}} ");
            t.lines().find_map(|l| l.strip_prefix(key.as_str())).map_or(0.0, |v| v.parse::<f64>().unwrap())
        };
        let before = total("exchange");
        let req = axum::http::Request::builder().method("POST").uri("/v1/service-token").body(axum::body::Body::from("not json")).unwrap();
        let _ = app.clone().oneshot(req).await.unwrap();
        assert!(total("exchange") >= before + 1.0, "exchange recorded");
        // A wrong method on a routed path records method_not_allowed.
        let before = series("mcp", "method_not_allowed");
        let req = axum::http::Request::builder().method("GET").uri("/mcp").body(axum::body::Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 405);
        assert!(series("mcp", "method_not_allowed") >= before + 1.0);
        // The notice route is POST only.
        let before = series("notices", "method_not_allowed");
        let req = axum::http::Request::builder().method("GET").uri("/v1/notices").body(axum::body::Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 405);
        assert!(series("notices", "method_not_allowed") >= before + 1.0);
        // The list route is GET only.
        let before = series("tasks", "method_not_allowed");
        let req = axum::http::Request::builder().method("POST").uri("/v1/tasks").body(axum::body::Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 405);
        assert!(series("tasks", "method_not_allowed") >= before + 1.0);
        // An unknown path (and /healthz) is not a route: the family rendering gains no such label.
        for path in ["/nope", "/healthz"] {
            let req = axum::http::Request::builder().uri(path).body(axum::body::Body::empty()).unwrap();
            let _ = app.clone().oneshot(req).await.unwrap();
        }
        let mut t = String::new();
        metrics::render(&mut t);
        assert!(!t.contains("route=\"nope\"") && !t.contains("route=\"healthz\"") && !t.contains("route=\"\""), "{t}");
    }

    #[tokio::test]
    async fn the_catalog_survives_either_builder_order() {
        let cat = Arc::new(kubeclaw_broker::Catalog {
            entries: vec![entry("a")],
        });
        let clock = || exchange::ManualClock::default().clock();
        // `with_exchange_clock` REBUILDS the exchange state: the catalog must be carried across it.
        let s = bare_state()
            .await
            .with_catalog(cat.clone())
            .with_exchange_clock(clock());
        assert_eq!(s.exchange.catalog.entries.len(), 1, "catalog then clock");
        let s = bare_state()
            .await
            .with_exchange_clock(clock())
            .with_catalog(cat);
        assert_eq!(s.exchange.catalog.entries.len(), 1, "clock then catalog");
        assert!(
            bare_state().await.exchange.catalog.entries.is_empty(),
            "positive control: a gateway nobody wired a catalog into has an EMPTY view (fail closed)"
        );
    }

    #[test]
    fn a_public_entry_is_refused_as_a_model_provider_upstream_with_the_new_message() {
        let public = kubeclaw_broker::CatalogEntry {
            requests: None,
            destination: kubeclaw_broker::Destination::Public {
                public: kubeclaw_broker::PublicPolicy {
                    hosts: vec!["example.org".into()],
                    any_public: false,
                    ports: vec![443],
                    allow_private_cidrs: vec![],
                },
            },
            ..entry("web-public")
        };
        let catalog = kubeclaw_broker::Catalog {
            entries: vec![entry("openai"), public],
        };
        let refused =
            GatewayConfig::from_lookup(env(&[(UP, "web-public"), (MODELS, "m")])).unwrap();
        let err = refused.check_catalog(&catalog).unwrap_err().to_string();
        assert!(
            err.contains(
                "must name a Host catalog entry (not a Range, Public, Tunnel, Verify or Tcp entry)"
            ),
            "{err}"
        );
        // Control: a Host entry of the same catalog is accepted.
        let accepted = GatewayConfig::from_lookup(env(&[(UP, "openai"), (MODELS, "m")])).unwrap();
        assert!(accepted.check_catalog(&catalog).is_ok());
    }

    #[test]
    fn token_extraction_matrix() {
        assert_eq!(extract_token(&hdrs(&[("x-api-key", "A")])), Ok("A".into()));
        assert_eq!(
            extract_token(&hdrs(&[("x-kubeclaw-delegation", "B")])),
            Ok("B".into())
        );
        assert_eq!(
            extract_token(&hdrs(&[("x-api-key", "A"), ("x-kubeclaw-delegation", "A")])),
            Ok("A".into()),
            "equal is fine"
        );
        assert_eq!(
            extract_token(&hdrs(&[("x-api-key", "A"), ("x-kubeclaw-delegation", "B")])),
            Err(Reason::ConflictingCredentials)
        );
        assert_eq!(extract_token(&hdrs(&[])), Err(Reason::NoToken));
        assert_eq!(
            extract_token(&hdrs(&[("x-api-key", "  ")])),
            Err(Reason::NoToken),
            "blank is absent"
        );
        // The stock SDK's other auth style is NOT accepted (Authorization is stripped by the broker anyway).
        assert_eq!(
            extract_token(&hdrs(&[("authorization", "Bearer A")])),
            Err(Reason::NoToken)
        );
    }

    #[test]
    fn run_scope_env_parses_enforce_and_audit_and_rejects_garbage() {
        use super::scope::ScopeMode;
        let with = |v: Option<&'static str>| GatewayConfig::from_lookup(move |k| (k == "KUBECLAW_GATEWAY_RUN_SCOPE").then(|| v.map(str::to_string)).flatten());
        assert_eq!(with(None).unwrap().run_scope, ScopeMode::Enforce, "default");
        assert_eq!(with(Some("enforce")).unwrap().run_scope, ScopeMode::Enforce);
        assert_eq!(with(Some("audit")).unwrap().run_scope, ScopeMode::Audit);
        for bad in ["", "Audit", "off", "true", " audit"] {
            let e = with(Some(bad)).unwrap_err().to_string();
            assert!(e.contains("KUBECLAW_GATEWAY_RUN_SCOPE"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn config_defaults_and_overrides() {
        let d = GatewayConfig::from_lookup(|_| None).unwrap();
        assert_eq!(
            (d.max_tokens_cap, d.max_nested_calls_per_turn, d.max_depth),
            (8192, 32, 3)
        );
        assert!(d.allowed_models.is_empty());
        assert_eq!(
            d.clone().with_default_model("m1").allowed_models,
            vec!["m1".to_string()]
        );
        let env = |k: &str| match k {
            "KUBECLAW_GATEWAY_ALLOWED_MODELS" => Some(" a , b,,c ".to_string()),
            "KUBECLAW_GATEWAY_MAX_TOKENS_CAP" => Some("100".to_string()),
            "KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TURN" => Some("5".to_string()),
            "KUBECLAW_GATEWAY_MAX_DEPTH" => Some("2".to_string()),
            _ => None,
        };
        let c = GatewayConfig::from_lookup(env).unwrap();
        assert_eq!(c.allowed_models, vec!["a", "b", "c"]);
        assert_eq!(
            (c.max_tokens_cap, c.max_nested_calls_per_turn, c.max_depth),
            (100, 5, 2)
        );
        assert_eq!(
            c.clone().with_default_model("zzz").allowed_models,
            vec!["a", "b", "c"],
            "explicit list wins"
        );
    }

    #[test]
    fn model_lines_name_each_operation_its_variable_and_the_default() {
        let d = GatewayConfig::from_lookup(|_| None).unwrap();
        let lines = d.model_lines("m1");
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].contains("/v1/messages") && lines[0].contains("[m1]") && lines[0].contains("unset"), "{lines:?}");
        assert!(lines[0].contains("KUBECLAW_GATEWAY_ALLOWED_MODELS"), "{lines:?}");
        assert!(lines[1].contains("/v1/chat/completions") && lines[1].contains("not configured"), "{lines:?}");
        assert!(lines[1].contains(CHAT_UPSTREAM_ENV), "{lines:?}");
        assert!(lines[2].contains("/v1/embeddings") && lines[2].contains("not configured"), "{lines:?}");
        assert!(lines[2].contains(EMBEDDINGS_UPSTREAM_ENV), "{lines:?}");

        let env = |k: &str| match k {
            "KUBECLAW_GATEWAY_ALLOWED_MODELS" => Some("a,b".to_string()),
            CHAT_UPSTREAM_ENV => Some("chat-up".to_string()),
            CHAT_MODELS_ENV => Some("c".to_string()),
            _ => None,
        };
        let c = GatewayConfig::from_lookup(env).unwrap();
        let lines = c.model_lines("m1");
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].contains("[a, b]") && lines[0].contains("(KUBECLAW_GATEWAY_ALLOWED_MODELS)"), "{lines:?}");
        assert!(!lines[0].contains("unset") && !lines[0].contains("m1"), "{lines:?}");
        assert!(lines[1].contains("/v1/chat/completions allows models [c]") && lines[1].contains(CHAT_MODELS_ENV), "{lines:?}");
        assert!(lines[2].contains("not configured"), "{lines:?}");
    }

    #[test]
    fn the_messages_server_tools_allow_list_defaults_empty_overrides_and_trims() {
        let get = |v: Option<&'static str>| {
            GatewayConfig::from_lookup(move |k| {
                (k == "KUBECLAW_GATEWAY_MESSAGES_SERVER_TOOLS")
                    .then(|| v.map(String::from))
                    .flatten()
            })
            .unwrap()
            .messages_server_tools
        };
        assert!(get(None).is_empty(), "default: nothing allowed");
        assert!(get(Some("")).is_empty());
        assert!(get(Some(" , ,")).is_empty(), "empty entries dropped");
        assert_eq!(
            get(Some(" web_search_ , bash_,,Text_")),
            vec!["web_search_", "bash_", "Text_"],
            "trimmed, order and case kept"
        );
    }

    #[test]
    fn the_service_call_rate_defaults_to_3000_overrides_and_rejects_zero() {
        assert_eq!(GatewayConfig::from_lookup(|_| None).unwrap().max_service_calls_per_minute, 3000);
        let k = "KUBECLAW_GATEWAY_MAX_SERVICE_CALLS_PER_MINUTE";
        let set = |v: &'static str| GatewayConfig::from_lookup(move |n| (n == k).then(|| v.to_string()));
        assert_eq!(set("5").unwrap().max_service_calls_per_minute, 5);
        assert_eq!(set("1").unwrap().max_service_calls_per_minute, 1, "the minimum");
        assert!(set("0").is_err(), "a zero rate would refuse every service call");
        assert!(set("lots").is_err());
        assert!(set("-1").is_err());
    }

    #[test]
    fn the_per_task_nested_budget_defaults_to_256_overrides_and_rejects_zero() {
        assert_eq!(
            GatewayConfig::from_lookup(|_| None)
                .unwrap()
                .max_nested_calls_per_task,
            256
        );
        let k = "KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TASK";
        let set =
            |v: &'static str| GatewayConfig::from_lookup(move |n| (n == k).then(|| v.to_string()));
        assert_eq!(set("5").unwrap().max_nested_calls_per_task, 5);
        assert!(
            set("0").is_err(),
            "a zero budget would refuse every task call"
        );
        assert!(set("lots").is_err());
    }

    fn with_env(pairs: &'static [(&'static str, &'static str)]) -> anyhow::Result<GatewayConfig> {
        GatewayConfig::from_lookup(move |n| pairs.iter().find(|(k, _)| *k == n).map(|(_, v)| v.to_string()))
    }

    #[test]
    fn pool_env_defaults_and_overrides() {
        use permits::Pool;
        let d = with_env(&[]).unwrap();
        assert_eq!(d.max_pre_auth, 64);
        let got = |c: &GatewayConfig| Pool::ALL.map(|p| (c.pools.limits(p).total, c.pools.limits(p).per_caller));
        assert_eq!(got(&d), [(48, 16), (32, 8), (16, 8), (16, 8), (8, 8), (32, 32)]);
        let o = with_env(&[
            ("KUBECLAW_GATEWAY_MAX_PRE_AUTH", "1024"),
            ("KUBECLAW_GATEWAY_MAX_IN_FLIGHT_LLM", "5"),
            ("KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_LLM", "5"),
            ("KUBECLAW_GATEWAY_MAX_IN_FLIGHT_MCP", "1"),
            ("KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_MCP", "1"),
            ("KUBECLAW_GATEWAY_MAX_IN_FLIGHT_MCP_NESTED", "1024"),
            ("KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_OTHER", "2"),
        ])
        .unwrap();
        assert_eq!(o.max_pre_auth, 1024);
        assert_eq!(got(&o), [(5, 5), (1, 1), (1024, 8), (16, 2), (8, 8), (32, 32)]);
    }

    #[test]
    fn run_waiter_caps_default_override_and_reject_bad_values() {
        let d = with_env(&[]).unwrap();
        assert_eq!(
            (d.pools.run_waiters.total, d.pools.run_waiters.per_caller),
            (32, 8)
        );
        let o = with_env(&[
            ("KUBECLAW_GATEWAY_MAX_RUN_WAITERS", "1024"),
            ("KUBECLAW_GATEWAY_MAX_RUN_WAITERS_PER_CAPABILITY", "100"),
        ])
        .unwrap();
        assert_eq!(
            (o.pools.run_waiters.total, o.pools.run_waiters.per_caller),
            (1024, 100)
        );
        for k in [
            "KUBECLAW_GATEWAY_MAX_RUN_WAITERS",
            "KUBECLAW_GATEWAY_MAX_RUN_WAITERS_PER_CAPABILITY",
        ] {
            for v in ["lots", "0", "1025", "-1", "", "1.5"] {
                let r = GatewayConfig::from_lookup(|n| (n == k).then(|| v.to_string()));
                assert!(r.is_err(), "{k}={v:?} must be refused");
            }
        }
        let e = with_env(&[("KUBECLAW_GATEWAY_MAX_RUN_WAITERS_PER_CAPABILITY", "33")])
            .unwrap_err()
            .to_string();
        assert!(e.contains("must not exceed"), "{e}");
        assert!(
            with_env(&[("KUBECLAW_GATEWAY_MAX_RUN_WAITERS", "4")]).is_err(),
            "the default per-capability cap 8 exceeds a total of 4"
        );
    }

    #[test]
    fn per_caller_cap_above_its_pool_is_a_startup_error() {
        let e = with_env(&[("KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_OTHER", "17")]).unwrap_err().to_string();
        assert!(e.contains("PER_CALLER_OTHER") && e.contains("must not exceed"), "{e}");
        assert!(with_env(&[("KUBECLAW_GATEWAY_MAX_IN_FLIGHT_LLM", "4")]).is_err(), "the default cap 16 exceeds a pool of 4");
        assert!(with_env(&[("KUBECLAW_GATEWAY_MAX_IN_FLIGHT_MCP", "8")]).is_ok(), "equal is allowed");
    }

    #[test]
    fn garbage_pool_values_are_rejected() {
        for k in [
            "KUBECLAW_GATEWAY_MAX_PRE_AUTH",
            "KUBECLAW_GATEWAY_MAX_IN_FLIGHT_LLM",
            "KUBECLAW_GATEWAY_MAX_IN_FLIGHT_MCP_NESTED",
            "KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_MCP",
        ] {
            for v in ["lots", "0", "1025", "-1", "", "1.5"] {
                let r = GatewayConfig::from_lookup(|n| (n == k).then(|| v.to_string()));
                assert!(r.is_err(), "{k}={v:?} must be refused");
            }
        }
    }

    #[test]
    fn config_rejects_garbage_numbers_and_zero() {
        let bad = |k: &'static str, v: &'static str| {
            GatewayConfig::from_lookup(move |n| (n == k).then(|| v.to_string()))
        };
        assert!(bad("KUBECLAW_GATEWAY_MAX_TOKENS_CAP", "lots").is_err());
        assert!(
            bad("KUBECLAW_GATEWAY_MAX_DEPTH", "0").is_err(),
            "depth 0 would refuse every call"
        );
        assert!(
            bad("KUBECLAW_GATEWAY_MAX_DEPTH", "300").is_err(),
            "depth is a u8"
        );
        assert!(bad("KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TURN", "0").is_err());
    }

    #[test]
    fn authorization_is_ignored_beside_a_real_credential_and_alone_is_no_token() {
        assert_eq!(
            extract_token(&hdrs(&[("x-api-key", "a"), ("authorization", "Bearer b")])),
            Ok("a".into()),
            "ignored, not a conflict"
        );
        assert_eq!(
            extract_token(&hdrs(&[
                ("x-kubeclaw-delegation", "d"),
                ("authorization", "Bearer b")
            ])),
            Ok("d".into())
        );
        assert_eq!(
            extract_token(&hdrs(&[("authorization", "Bearer b")])),
            Err(Reason::NoToken)
        );
    }

    const UP: &str = "KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM";
    const PATH: &str = "KUBECLAW_GATEWAY_EMBEDDINGS_PATH";
    const MODELS: &str = "KUBECLAW_GATEWAY_EMBEDDINGS_MODELS";
    const MAXB: &str = "KUBECLAW_GATEWAY_EMBEDDINGS_MAX_RESPONSE_BYTES";

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }
    fn emb(pairs: &[(&str, &str)]) -> anyhow::Result<Option<EmbeddingsConfig>> {
        GatewayConfig::from_lookup(env(pairs)).map(|c| c.embeddings)
    }

    #[test]
    fn embeddings_are_off_when_unset_and_have_defaults_when_set() {
        assert_eq!(
            GatewayConfig::from_lookup(|_| None).unwrap().embeddings,
            None
        );
        assert_eq!(emb(&[(UP, "  ")]).unwrap(), None, "blank is unset");
        let c = emb(&[(UP, "embeddings"), (MODELS, " m1 , m2,,")])
            .unwrap()
            .unwrap();
        assert_eq!(
            c,
            EmbeddingsConfig {
                upstream: "embeddings".into(),
                path: "/v1/embeddings".into(),
                models: vec!["m1".into(), "m2".into()],
                max_response_bytes: 8 * 1024 * 1024,
            }
        );
        let o = emb(&[
            (UP, "emb-2"),
            (MODELS, "m"),
            (PATH, "/openai/v1/embeddings"),
            (MAXB, "4096"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            (o.upstream.as_str(), o.path.as_str(), o.max_response_bytes),
            ("emb-2", "/openai/v1/embeddings", 4096)
        );
    }

    #[test]
    fn embeddings_upstream_requires_models_and_stray_settings_are_errors() {
        assert!(
            emb(&[(UP, "embeddings")]).is_err(),
            "upstream without models"
        );
        assert!(emb(&[(UP, "embeddings"), (MODELS, " , ,")]).is_err());
        for (k, v) in [(MODELS, "m"), (PATH, "/p"), (MAXB, "2048")] {
            let e = emb(&[(k, v)]).unwrap_err().to_string();
            assert!(e.contains(k) && e.contains(UP), "{e}");
        }
        // positive control: the same settings WITH the upstream are fine
        assert!(emb(&[
            (UP, "embeddings"),
            (MODELS, "m"),
            (PATH, "/p"),
            (MAXB, "2048")
        ])
        .is_ok());
    }

    const CUP: &str = "KUBECLAW_GATEWAY_CHAT_UPSTREAM";
    const CPATH: &str = "KUBECLAW_GATEWAY_CHAT_PATH";
    const CMODELS: &str = "KUBECLAW_GATEWAY_CHAT_MODELS";
    const CMAXB: &str = "KUBECLAW_GATEWAY_CHAT_MAX_RESPONSE_BYTES";

    fn chat(pairs: &[(&str, &str)]) -> anyhow::Result<Option<ChatConfig>> {
        GatewayConfig::from_lookup(env(pairs)).map(|c| c.chat)
    }

    #[test]
    fn chat_is_off_when_unset_and_has_defaults_when_set() {
        assert_eq!(GatewayConfig::from_lookup(|_| None).unwrap().chat, None);
        assert_eq!(chat(&[(CUP, "  ")]).unwrap(), None, "blank is unset");
        let c = chat(&[(CUP, "chat"), (CMODELS, " m1 , m2,,")])
            .unwrap()
            .unwrap();
        assert_eq!(
            c,
            ChatConfig {
                upstream: "chat".into(),
                path: "/v1/chat/completions".into(),
                models: vec!["m1".into(), "m2".into()],
                max_response_bytes: 8 * 1024 * 1024,
            }
        );
        let o = chat(&[
            (CUP, "oai"),
            (CMODELS, "m"),
            (CPATH, "/openai/v1/chat/completions"),
            (CMAXB, "4096"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            (o.upstream.as_str(), o.path.as_str(), o.max_response_bytes),
            ("oai", "/openai/v1/chat/completions", 4096)
        );
        // the operations are configured independently
        let both = GatewayConfig::from_lookup(env(&[
            (UP, "embeddings"),
            (MODELS, "e"),
            (CUP, "chat"),
            (CMODELS, "c"),
        ]))
        .unwrap();
        assert_eq!(both.embeddings.unwrap().models, vec!["e".to_string()]);
        assert_eq!(both.chat.unwrap().models, vec!["c".to_string()]);
        assert!(
            emb(&[(CUP, "chat"), (CMODELS, "c")]).unwrap().is_none(),
            "chat settings never configure embeddings"
        );
    }

    #[test]
    fn chat_upstream_requires_models_and_stray_settings_are_errors() {
        assert!(chat(&[(CUP, "chat")]).is_err(), "upstream without models");
        assert!(chat(&[(CUP, "chat"), (CMODELS, " , ,")]).is_err());
        for (k, v) in [(CMODELS, "m"), (CPATH, "/p"), (CMAXB, "2048")] {
            let e = chat(&[(k, v)]).unwrap_err().to_string();
            assert!(
                e.contains(k) && e.contains(CUP) && e.contains("chat operation"),
                "{e}"
            );
        }
        // positive control: the same settings WITH the upstream are fine
        assert!(chat(&[
            (CUP, "chat"),
            (CMODELS, "m"),
            (CPATH, "/p"),
            (CMAXB, "2048")
        ])
        .is_ok());
    }

    /// The id, path and size rules are ONE implementation: run the identical matrix over both
    /// operations so they cannot drift (mutation 15 skips the path rule for chat only).
    #[test]
    fn both_operations_enforce_the_same_id_path_and_size_rules() {
        for opr in [&EMBEDDINGS_ENV, &CHAT_ENV] {
            let cfg = |pairs: &[(&str, &str)]| {
                GatewayConfig::from_lookup(env(pairs)).map(|c| {
                    if opr.name == "chat" {
                        c.chat
                    } else {
                        c.embeddings
                    }
                })
            };
            let with = |k: &str, v: &str| {
                cfg(&[(opr.upstream, "up"), (opr.models, "m"), (k, v)]).map(|_| ())
            };
            let name = opr.name;
            let long64 = "a".repeat(64);
            for bad in [
                "kubeclaw-gateway",
                "Up",
                "a/b",
                "a b",
                long64.as_str(),
                "a.b",
                "a?b",
                "a#b",
                "a\\b",
                "a\nb",
                "é",
            ] {
                assert!(
                    cfg(&[(opr.upstream, bad), (opr.models, "m")]).is_err(),
                    "{name}: id {bad:?}"
                );
            }
            assert!(
                cfg(&[(opr.upstream, "emb_2-x"), (opr.models, "m")]).is_ok(),
                "{name}"
            );
            let long63 = "a".repeat(63);
            assert!(
                cfg(&[(opr.upstream, long63.as_str()), (opr.models, "m")]).is_ok(),
                "{name}: 63 chars ok"
            );
            for bad in [
                "v1/x",
                "/",
                "//a",
                "/a//b",
                "/a/./b",
                "/a/../b",
                "/a/",
                "/a?x=1",
                "/a#f",
                "/a\\b",
                "/a b",
                "/a..b",
                "/a..b/../c",
                "/a\u{0}b",
                "/a\tb",
                "/a\u{7f}b",
                "/\u{e9}",
            ] {
                assert!(with(opr.path, bad).is_err(), "{name}: path {bad:?}");
            }
            assert!(with(opr.path, "/openai/v1/x").is_ok(), "{name}");
            assert!(
                with(opr.path, format!("/{}", "a".repeat(256)).as_str()).is_err(),
                "{name}: >256"
            );
            assert!(
                with(opr.max_response_bytes, "1023")
                    .unwrap_err()
                    .to_string()
                    .contains("at least 1024"),
                "{name}"
            );
            assert!(with(opr.max_response_bytes, "1024").is_ok(), "{name}");
            assert!(with(opr.max_response_bytes, "16777216").is_ok(), "{name}");
            assert!(with(opr.max_response_bytes, "16777217").is_err(), "{name}");
            assert!(with(opr.max_response_bytes, "lots").is_err(), "{name}");
            // the default path is the operation's own
            let d = cfg(&[(opr.upstream, "up"), (opr.models, "m")])
                .unwrap()
                .unwrap();
            assert_eq!(d.path, opr.default_path, "{name}");
        }
        assert_eq!(CHAT_ENV.default_path, "/v1/chat/completions");
        assert_eq!(EMBEDDINGS_ENV.default_path, "/v1/embeddings");
    }

    /// R8: one catalog entry may serve both operations (one `openai` entry, two paths).
    #[test]
    fn one_entry_id_may_serve_both_operations() {
        let c = GatewayConfig::from_lookup(env(&[
            (UP, "openai"),
            (MODELS, "text-embedding-3-small"),
            (CUP, "openai"),
            (CMODELS, "gpt-4o-mini"),
        ]))
        .unwrap();
        let (e, ch) = (c.embeddings.unwrap(), c.chat.unwrap());
        assert_eq!(e.upstream, ch.upstream);
        assert_ne!(e.path, ch.path, "the path selects the route");
    }

    #[tokio::test]
    async fn the_router_builds_with_the_self_routes_beside_the_external_id_routes_and_the_output_limits_have_their_defaults() {
        // matchit panics at build on a conflicting route: building is the assertion (plan-time check (a): it does not; the dispatch
        // half is the integration test `a_reporting_only_token_is_refused_by_every_other_route`, whose `/v1/tasks/self/complete`,
        // `/v1/tasks/SELF/progress` and `/v1/tasks/selfie/progress` rows prove matchit backtracks to `:external_id`).
        let state = Arc::new(bare_state().await);
        assert_eq!(state.output_permits.available_permits(), 2);
        assert_eq!(state.task_output_max_bytes, 32 * 1024 * 1024);
        let _router = router(state);
        let tuned = bare_state().await.with_task_output_max_bytes(1_048_576).with_output_permits(0);
        assert_eq!((tuned.task_output_max_bytes, tuned.output_permits_available()), (1_048_576, 0));
    }
}

#[cfg(test)]
mod pipeline_unit_tests {
    //! `target_unknown` (spec §13 C5) is pinned here against a real database
    //! at the pipeline level (the HTTP-level `/mcp` cases live in `tests/gateway_pipeline.rs`).
    use super::*;
    use kubeclaw_policy::SqlPolicyEngine;

    #[tokio::test]
    async fn a_declared_but_deleted_capability_target_is_refused_target_unknown_and_audited() {
        let (pool, _db) = kubeclaw_test_support::fresh_db().await;
        let state = GatewayState::try_new(
            pool.clone(),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            Some(KeyRing::generate("k1")),
            Arc::new(LiveTurns::default()),
            GatewayConfig::from_lookup(|_| None).unwrap(),
            "http://b",
        )
        .unwrap();
        let user: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO "user" (username, kind) VALUES ('svc:a', 'service') RETURNING id"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let img = format!("registry.example/x@sha256:{}", "0".repeat(64));
        for (name, uses) in [("a", r#"{"llm":false,"capabilities":["b"]}"#), ("b", "{}")] {
            sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ($1, $2, $3, '{}', '{}', $4::jsonb)")
                .bind(name).bind(&img).bind(format!("http://{name}:8080/mcp")).bind(uses).execute(&pool).await.unwrap();
        }
        let role = uuid::Uuid::new_v4();
        sqlx::query("INSERT INTO role (id, name) VALUES ($1, 'r')")
            .bind(role)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'capability:b')").bind(role).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
        )
        .bind(role)
        .bind(user.to_string())
        .execute(&pool)
        .await
        .unwrap();
        let claims = DelegationClaims { tree: None, cid: None,
            agent_run: None,
            guard_hops: None,
            sub: user.to_string(),
            via: "capability:a".into(),
            mode: DelegationMode::Service,
            turn_id: None,
            channel_instance: None,
            conversation_ref: None,
            depth: 1,
            epoch: Some(0),
            task_id: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        };
        let target = Target::Capability("b".into());
        let principal = PrincipalId(user);
        // Positive control: registered + declared + granted passes steps 6-7.
        admit_target(&state, &claims, principal, &None, &target, None)
            .await
            .expect("registered target passes");
        sqlx::query("DELETE FROM capability_manifest WHERE name = 'b'")
            .execute(&pool)
            .await
            .unwrap();
        let r = admit_target(&state, &claims, principal, &None, &target, None).await;
        assert_eq!(r, Err(Reason::TargetUnknown));
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny' AND reason LIKE 'target_unknown%' AND via = 'capability:a'")
            .bind(user).fetch_one(&pool).await.unwrap();
        assert_eq!(n, 1);
    }
}

#[cfg(test)]
mod task_admission_tests {
    use super::*;

    fn running(
        source: &str,
        capability: &str,
        principal: PrincipalId,
    ) -> kubeclaw_store::task::RunningTask {
        kubeclaw_store::task::RunningTask {
            id: kubeclaw_store::task::TaskId(uuid::Uuid::new_v4()),
            source: source.into(),
            principal,
            capability: capability.into(),
            channel_instance: "chan".into(),
            conversation_ref: "conv".into(),
            deadline_at: chrono::Utc::now(),
            budgeted: false,
            budget_tokens: None,
            budget_cost_microusd: None,
            spent_tokens: 0,
            spent_cost_microusd: 0,
        }
    }

    fn claims(sub: PrincipalId, via: &str, depth: u8, channel: &str) -> DelegationClaims {
        DelegationClaims { tree: None, cid: None,
            agent_run: None,
            guard_hops: None,
            sub: sub.0.to_string(),
            via: via.into(),
            mode: DelegationMode::Task,
            turn_id: None,
            channel_instance: Some(channel.into()),
            conversation_ref: Some("conv".into()),
            depth,
            epoch: Some(0),
            task_id: Some(uuid::Uuid::new_v4().to_string()),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        }
    }

    #[test]
    fn a_job_row_requires_the_tool_via_at_depth_one_and_a_capability_row_the_capability_via() {
        let p = PrincipalId(uuid::Uuid::new_v4());
        let job = running("job", "slow", p);
        assert!(task_claims_consistent(
            &job,
            p,
            &claims(p, "tool:slow", 1, "chan")
        ));
        assert!(
            !task_claims_consistent(&job, p, &claims(p, "capability:slow", 1, "chan")),
            "a capability via is not the job's"
        );
        assert!(!task_claims_consistent(
            &job,
            p,
            &claims(p, "tool:other", 1, "chan")
        ));
        assert!(
            task_claims_consistent(&job, p, &claims(p, "capability:y", 2, "chan")),
            "a depth-2 child carries the callee's via"
        );
        let other = PrincipalId(uuid::Uuid::new_v4());
        // The helper compares task.principal with its ARGUMENT principal (production passes the one parsed from claims.sub).
        assert!(
            !task_claims_consistent(&job, other, &claims(other, "tool:slow", 1, "chan")),
            "wrong principal"
        );
        assert!(
            !task_claims_consistent(&job, p, &claims(p, "tool:slow", 1, "other-chan")),
            "wrong channel"
        );
        // Positive controls for the capability source (unchanged G5b behaviour).
        let cap = running("capability", "rag", p);
        assert!(task_claims_consistent(
            &cap,
            p,
            &claims(p, "capability:rag", 1, "chan")
        ));
        assert!(!task_claims_consistent(
            &cap,
            p,
            &claims(p, "tool:rag", 1, "chan")
        ));
    }

    /// Spec 4.4 / D5: the delegation minted for an `all` guard (`service_delegation`) is admitted by the REAL service arm while
    /// `svc:<capability>` is active, and refused (`TokenRevoked`) once its epoch is rotated.
    #[tokio::test]
    async fn an_all_guards_service_delegation_is_admitted_until_the_epoch_rotates() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let ring = KeyRing::generate("k1");
        let state = GatewayState::try_new(
            pool.clone(),
            Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
            Some(ring.clone()),
            Arc::new(crate::turn::live::LiveTurns::default()),
            GatewayConfig::from_lookup(|_| None).unwrap().with_default_model("m"),
            "http://127.0.0.1:1",
        )
        .unwrap();
        let id: uuid::Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, kind, status) VALUES ('svc:g', 'service', 'active') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
        let uses = kubeclaw_store::registry::Uses { llm: true, ..Default::default() };
        let tok = crate::turn::delegation::service_delegation(&pool, &ring, "g", &uses, None).await.unwrap().expect("a token");
        let claims = ring.verify_delegation(&tok).unwrap();
        let (principal, channel) = admit_session(&state, &claims, "llm", false).await.expect("admitted while svc:g is active");
        assert_eq!((principal.0, channel), (id, None));
        kubeclaw_store::identity::rotate_service_token_epoch(&pool, "g").await.unwrap().expect("rotated");
        assert!(
            matches!(admit_session(&state, &claims, "llm", false).await, Err(Reason::TokenRevoked)),
            "the outstanding delegation is revoked by the rotation"
        );
        let fresh = ring.verify_delegation(&crate::turn::delegation::service_delegation(&pool, &ring, "g", &uses, None).await.unwrap().unwrap()).unwrap();
        assert!(admit_session(&state, &fresh, "llm", false).await.is_ok(), "control: a delegation minted after the rotation is admitted");
    }
}
