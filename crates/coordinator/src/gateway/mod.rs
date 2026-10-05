//! The workload gateway (docs/specs/2026-10-02-v2-capability-composition.md):
//! a second HTTP listener, reachable by workloads only through the broker's
//! `kubeclaw-gateway` passthrough route. Every request runs the ordered
//! pipeline in `admit` (spec §4.7); any failure ends the request with an
//! Anthropic-shape error and NO later step runs.

pub mod error;
pub mod mcp;
pub mod messages;
pub mod operation;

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
pub const MAX_IN_FLIGHT: usize = 64;
/// Pre-auth body read deadline: the in-flight permit is held while the body
/// is read, so a stalled client must not pin it (slowloris). Deliberately NOT
/// a whole-request timeout, which would kill SSE streams.
pub const BODY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Overall deadline of one `/mcp` request after its body is read (a callee call
/// timeout plus slack): a hung callee must not pin an in-flight permit.
pub const MCP_REQUEST_DEADLINE: std::time::Duration = std::time::Duration::from_secs(35);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayConfig {
    /// Empty means "default to the turn model" -- see `with_default_model`.
    pub allowed_models: Vec<String>,
    pub max_tokens_cap: u64,
    pub max_nested_calls_per_turn: u32,
    pub max_depth: u8,
    /// `KUBECLAW_IDENTITY_TOKEN_MAX_BYTES` (spec §3.4): the byte budget of one full
    /// encoded identity token. Read here because this is where the coordinator's env
    /// parsing lives; the turn loop gets the same value through `TurnDeps`.
    pub identity_token_max_bytes: usize,
}

fn parse_num<T: std::str::FromStr + PartialOrd>(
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
                anyhow::bail!("{name} must be at least the minimum allowed value");
            }
            Ok(v)
        }
    }
}

impl GatewayConfig {
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let allowed_models = get("KUBECLAW_GATEWAY_ALLOWED_MODELS")
            .map(|s| {
                s.split(',')
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty())
                    .collect()
            })
            .unwrap_or_default();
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
        })
    }

    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// The default allow-list is `[TurnDeps.model]` (spec §4.4).
    pub fn with_default_model(mut self, model: &str) -> Self {
        if self.allowed_models.is_empty() {
            self.allowed_models.push(model.to_string());
        }
        self
    }
}

pub struct GatewayState {
    pub pool: PgPool,
    pub policy: Arc<dyn PolicyEngine + Send + Sync>,
    pub keyring: KeyRing,
    pub live_turns: Arc<LiveTurns>,
    pub config: GatewayConfig,
    pub upstream: Arc<UpstreamClient>,
    /// The client `/mcp tools/list` and `tools/call` dial capabilities with.
    pub capabilities: Arc<dyn CapabilityClient>,
    pub(crate) permits: Arc<Semaphore>,
    pub(crate) body_read_timeout: std::time::Duration,
    pub(crate) mcp_deadline: std::time::Duration,
}

impl GatewayState {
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
        Ok(GatewayState {
            pool,
            policy,
            keyring,
            live_turns,
            config,
            upstream,
            capabilities: Arc::new(HttpMcpClient::new(
                crate::capability::CAPABILITY_CALL_TIMEOUT,
            )),
            permits: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
            body_read_timeout: BODY_READ_TIMEOUT,
            mcp_deadline: MCP_REQUEST_DEADLINE,
        })
    }

    /// Replaces the capability client (default: `HttpMcpClient`).
    pub fn with_capabilities(mut self, c: Arc<dyn CapabilityClient>) -> Self {
        self.capabilities = c;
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

    /// Test hook (the fixed production value is `MAX_IN_FLIGHT`).
    pub fn with_max_in_flight(mut self, n: usize) -> Self {
        self.permits = Arc::new(Semaphore::new(n));
        self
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
    let token = extract_token(headers)?;
    state.keyring.verify_delegation(&token).map_err(|e| {
        // Debug-escaped (a `kid` is attacker-influenced); no token material in `e`.
        tracing::warn!(error = ?e, "gateway refused a delegation token");
        Reason::BadToken
    })
}

pub(crate) enum Target {
    Llm,
    Capability(String),
}

impl Target {
    pub(crate) fn resource(&self) -> String {
        match self {
            Target::Llm => "llm:messages".to_string(),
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
) -> Reason {
    match kubeclaw_store::audit::write_gateway_refusal(
        &state.pool,
        principal.0,
        via,
        resource,
        reason.code(),
    )
    .await
    {
        Ok(()) => reason,
        Err(e) => {
            tracing::error!(error = ?e, "writing a gateway refusal audit row failed; failing closed");
            Reason::Internal
        }
    }
}

fn internal(what: &'static str) -> impl Fn(anyhow::Error) -> Reason {
    move |e| {
        tracing::error!(error = ?e, "{what}");
        Reason::Internal
    }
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
        DelegationMode::Turn => claims.channel_instance.clone().map(ChannelInstanceId),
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
        )
        .await);
    }

    // Step 5: mode check.
    match claims.mode {
        DelegationMode::Turn => {
            let turn_id = claims.turn_id.as_deref().unwrap_or_default();
            if !state.live_turns.is_live(turn_id) {
                return Err(
                    refuse(state, principal, &via, audit_resource, Reason::TurnEnded).await,
                );
            }
        }
        DelegationMode::Service => {
            let row: Option<(String, String, i32)> =
                sqlx::query_as(r#"SELECT kind, status, token_epoch FROM "user" WHERE id = $1"#)
                    .bind(principal.0)
                    .fetch_optional(&state.pool)
                    .await
                    .map_err(|e| internal("gateway mode check failed")(e.into()))?;
            let Some((kind, status, token_epoch)) = row else {
                return Err(
                    refuse(state, principal, &via, audit_resource, Reason::WrongKind).await,
                );
            };
            if kind != "service" {
                return Err(
                    refuse(state, principal, &via, audit_resource, Reason::WrongKind).await,
                );
            }
            if status != "active" {
                return Err(refuse(
                    state,
                    principal,
                    &via,
                    audit_resource,
                    Reason::PrincipalDisabled,
                )
                .await);
            }
            if claims.epoch.unwrap_or(-1) < token_epoch {
                return Err(
                    refuse(state, principal, &via, audit_resource, Reason::TokenRevoked).await,
                );
            }
        }
    }
    Ok((principal, channel))
}

/// Steps 6-9. `charge` is `None` for requests that stop after step 7
/// (`/mcp` `tools/list`).
pub(crate) async fn admit_target(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    channel: &Option<ChannelInstanceId>,
    target: &Target,
    charge: Option<QuotaKind>,
) -> Result<(), Reason> {
    let resource = target.resource();
    let via = claims.via.clone();

    // Step 6: the declared check, against the LIVE manifest of `via` (no snapshot in the token).
    let uses = match via.split_once(':') {
        Some(("tool", name)) => registry::get_tool(&state.pool, name)
            .await
            .map(|m| m.map(|m| m.uses)),
        Some(("capability", name)) => registry::get_capability(&state.pool, name)
            .await
            .map(|m| m.map(|m| m.uses)),
        _ => Ok(None),
    }
    .map_err(internal("gateway manifest read failed"))?;
    let Some(uses) = uses else {
        return Err(refuse(state, principal, &via, &resource, Reason::ViaUnknown).await);
    };
    let declared = match target {
        Target::Llm => uses.llm,
        Target::Capability(y) => uses.capabilities.iter().any(|c| c == y),
    };
    if !declared {
        return Err(refuse(state, principal, &via, &resource, Reason::NotDeclared).await);
    }

    // A declared capability that has since been deleted (spec §4.2, C5).
    if let Target::Capability(y) = target {
        let known = registry::get_capability(&state.pool, y)
            .await
            .map_err(internal("gateway target lookup failed"))?;
        if known.is_none() {
            return Err(refuse(state, principal, &via, &resource, Reason::TargetUnknown).await);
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
        })
        .await
        .map_err(internal("gateway authorize failed"))?;
    if !matches!(decision, Decision::Allow) {
        return Err(Reason::NotPermitted);
    }

    // Step 8: per-turn nested budget (turn mode), shared across LLM and /mcp calls.
    // The 8-then-9 order is deliberate (spec §4.7): a quota-refused call has
    // already consumed nested budget, and its `allow` audit row from step 7
    // means "authorized", not "served".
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

    // Step 9: quota. LLM calls charge the principal AND (turn mode) the channel;
    // `/mcp tools/call` charges `tool_invocation` against `sub` only.
    if let Some(kind) = charge {
        let ch = if kind == QuotaKind::LlmCall {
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
async fn healthz() -> &'static str {
    "ok"
}
async fn not_found() -> Response {
    Reason::NotFound.into_response()
}
async fn method_not_allowed() -> Response {
    Reason::MethodNotAllowed.into_response()
}

/// Routes exactly `POST /v1/messages`, `GET /healthz` (and, in cycle 2, `POST /mcp`);
/// anything else is a 404/405 in the Anthropic error shape.
pub fn router(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route(
            "/v1/messages",
            post(operation::handler::<messages::Messages>).fallback(method_not_allowed),
        )
        .route("/mcp", post(mcp::handler).fallback(method_not_allowed))
        .route("/healthz", get(healthz).fallback(method_not_allowed))
        .fallback(not_found)
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let claims = DelegationClaims {
            sub: user.to_string(),
            via: "capability:a".into(),
            mode: DelegationMode::Service,
            turn_id: None,
            channel_instance: None,
            conversation_ref: None,
            depth: 1,
            epoch: Some(0),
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
