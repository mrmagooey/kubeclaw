//! `CapabilityClient`: the seam between the turn loop and a long-running
//! MCP server that provides tools (and, later, hooks — Task 5) for a
//! conversation turn. Sibling to `LlmProvider` (`crates/coordinator/src/llm/mod.rs`)
//! and `JobRunner` (`crates/coordinator/src/jobs/mod.rs`): the coordinator
//! is a capability's only client and dials it directly, the same way it
//! dials the broker for an LLM completion or Kubernetes for a tool Job.
//!
//! One implementation ships here — `HttpMcpClient`, a minimal MCP
//! streamable-HTTP client (`mcp.rs`) — plus a scripted fake for tests that
//! must not depend on a live capability server (`fake.rs`).
//!
//! `McpTool.name` is deliberately the capability's OWN unqualified name.
//! Qualifying/namespacing tool names across multiple capabilities is a
//! later task's job (Task 4); nothing in this module ever prefixes one.

use async_trait::async_trait;

/// Why a capability call failed, as far as the coordinator can tell from the transport (G6c, spec section 5.2). The
/// closed set is what makes `last_error` safe to store and serve: it is built from the class and the HTTP status ONLY.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorClass {
    ConnectRefused,
    Dns,
    Timeout,
    Tls,
    Connection,
    Http5xx,
    InvalidResponse,
    Http4xx,
    McpError,
    /// An error that carries no transport classification: a fake, or a local failure of `HttpMcpClient` before any I/O (no broker
    /// configured for an upstream route, or the broker token could not be minted). It is not a `before_response` class, so a call
    /// site never advances the breaker on it; an opportunistic listing observation does (the failure is deterministic and the
    /// capability is unusable).
    Unclassified,
}

impl ErrorClass {
    /// Whether an OPPORTUNISTIC observation of this class counts toward unreachability. A 4xx or an MCP application
    /// error is user-specific (a bad token, a bad argument): one user must not be able to hide a capability from everyone.
    pub fn advances(self) -> bool {
        !matches!(self, Self::Http4xx | Self::McpError)
    }

    /// Whether a failure of this class happened BEFORE the capability answered (it could not be dialled). The only
    /// classes that may advance the breaker from a call/hook site, whose request carries user-chosen arguments: a 5xx, an
    /// invalid body or a timeout there can be the arguments' doing (Correction C4).
    pub fn before_response(self) -> bool {
        matches!(
            self,
            Self::ConnectRefused | Self::Dns | Self::Tls | Self::Connection
        )
    }

    /// The `last_error` token. Always matches `^[a-z0-9_]+$` and is far below the 256-character column bound.
    pub fn code(self, status: Option<u16>) -> String {
        match (self, status) {
            (Self::ConnectRefused, _) => "connect_refused".to_string(),
            (Self::Dns, _) => "dns".to_string(),
            (Self::Timeout, _) => "timeout".to_string(),
            (Self::Tls, _) => "tls".to_string(),
            (Self::Connection, _) => "connection".to_string(),
            (Self::Http5xx | Self::Http4xx | Self::InvalidResponse, Some(s)) => format!("http_{s}"),
            (Self::Http5xx | Self::Http4xx, None) => "http_error".to_string(),
            (Self::InvalidResponse, None) => "invalid_response".to_string(),
            (Self::McpError, _) => "mcp_error".to_string(),
            (Self::Unclassified, _) => "error".to_string(),
        }
    }
}

/// The typed error `HttpMcpClient` attaches to every failure (attached with `anyhow::Error::new`, read back with
/// `classify`). `Display` is the message the untyped error always had, so logs and the model-visible tool-error text are
/// unchanged; the message may name the endpoint and is NEVER used for `last_error` (SD1).
#[derive(Debug)]
pub struct CapabilityError {
    pub class: ErrorClass,
    pub status: Option<u16>,
    message: String,
    /// The capability's own JSON-RPC `error.message`, when it answered with one. Capability-authored text for the model
    /// (unlike `message`, which may name the endpoint); the only part of a failure the model sees besides the code.
    rpc_message: Option<String>,
    /// The failure happened in the `tools/call` phase of a call (not in `initialize` or `notifications/initialized`).
    call_phase: bool,
}

impl CapabilityError {
    pub fn err(
        class: ErrorClass,
        status: Option<u16>,
        message: impl Into<String>,
    ) -> anyhow::Error {
        anyhow::Error::new(CapabilityError {
            class,
            status,
            message: message.into(),
            rpc_message: None,
            call_phase: false,
        })
    }

    /// Like `err`, for an answer carrying a JSON-RPC error: `rpc_message` is that error's own `message`.
    pub fn err_with_rpc_message(
        class: ErrorClass,
        status: Option<u16>,
        message: impl Into<String>,
        rpc_message: impl Into<String>,
    ) -> anyhow::Error {
        anyhow::Error::new(CapabilityError {
            class,
            status,
            message: message.into(),
            rpc_message: Some(rpc_message.into()),
            call_phase: false,
        })
    }
}

/// Marks a failure as one of the `tools/call` request itself. An error that is not a `CapabilityError` is returned unchanged.
pub(crate) fn mark_call_phase(e: anyhow::Error) -> anyhow::Error {
    match e.downcast::<CapabilityError>() {
        Ok(mut c) => {
            c.call_phase = true;
            anyhow::Error::new(c)
        }
        Err(e) => e,
    }
}

/// True for a `Timeout` that cut the `tools/call` request, as opposed to one of the session setup before it.
pub fn timed_out_in_call(e: &anyhow::Error) -> bool {
    e.downcast_ref::<CapabilityError>().is_some_and(|c| c.class == ErrorClass::Timeout && c.call_phase)
}

/// The capability's own JSON-RPC `error.message`, if the failure carries one anywhere in its context chain.
pub fn rpc_message(e: &anyhow::Error) -> Option<&str> {
    e.downcast_ref::<CapabilityError>()
        .and_then(|c| c.rpc_message.as_deref())
}

impl std::fmt::Display for CapabilityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CapabilityError {}

/// The class and status of a capability failure, if it carries a `CapabilityError` anywhere in its context chain.
pub fn classify(e: &anyhow::Error) -> Option<(ErrorClass, Option<u16>)> {
    e.downcast_ref::<CapabilityError>()
        .map(|c| (c.class, c.status))
}

/// The class of a non-2xx answer (5xx, 4xx, or a 1xx/3xx that is never followed).
pub(crate) fn classify_status(status: u16) -> ErrorClass {
    match status {
        500..=599 => ErrorClass::Http5xx,
        400..=499 => ErrorClass::Http4xx,
        _ => ErrorClass::InvalidResponse,
    }
}

pub mod fake;
pub mod health;
pub mod mcp;
pub mod metrics;
pub mod probe;
pub mod progress;
pub(crate) mod sse;
pub mod structured;
pub mod tool_policy;

pub use fake::FakeCapability;
pub use mcp::HttpMcpClient;

/// Request timeout for every capability (MCP) call. Moved here from the
/// coordinator binary so `delegation_ttl` and the HTTP client share ONE value.
pub const CAPABILITY_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// TTL of a delegation token minted for one capability/hook call
/// (spec §4.6): the call timeout + 5 s, so it outlives exactly the call.
pub fn delegation_ttl() -> std::time::Duration {
    delegation_ttl_for(CAPABILITY_CALL_TIMEOUT)
}

/// TTL of a delegation (or broker) token for a call allowed `call_timeout`: the timeout + 5 s.
pub fn delegation_ttl_for(call_timeout: std::time::Duration) -> std::time::Duration {
    call_timeout + std::time::Duration::from_secs(5)
}

/// How long one `tools/call` may take (docs/specs/2026-12-24-v2-long-running-tools.md LT7).
/// `declared` is the manifest's per-tool value, `ceiling` the operator's maximum, `default` the client's default request
/// timeout and `left` the time the surrounding turn, run or request still has. A call at or below `default` is never clamped;
/// an extended one is cut to `left` but never below `default`.
pub fn effective_call_timeout(
    declared: Option<std::time::Duration>,
    ceiling: std::time::Duration,
    default: std::time::Duration,
    left: Option<std::time::Duration>,
) -> std::time::Duration {
    let base = declared.map_or(default, |d| d.min(ceiling));
    if base <= default {
        return base;
    }
    match left {
        Some(left) => base.min(left.max(default)),
        None => base,
    }
}

use kubeclaw_store::registry::Upstream;

/// How one capability is reached (docs/specs/2026-11-09-v2-capability-upstream.md section 5). `Direct` is today's behaviour: dial
/// `endpoint` with the KubeClaw identity bearer. `Broker` goes to `url` (`<broker base>/<entry><endpoint path and query>`) with a
/// broker token for `entry`, and nothing KubeClaw-minted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpTarget {
    Direct { endpoint: String },
    Broker { url: String, entry: String },
}

impl McpTarget {
    pub fn direct(endpoint: &str) -> Self {
        McpTarget::Direct { endpoint: endpoint.to_string() }
    }
    pub fn url(&self) -> &str {
        match self {
            McpTarget::Direct { endpoint } => endpoint,
            McpTarget::Broker { url, .. } => url,
        }
    }
    pub fn is_broker(&self) -> bool {
        matches!(self, McpTarget::Broker { .. })
    }
    pub fn entry(&self) -> Option<&str> {
        match self {
            McpTarget::Broker { entry, .. } => Some(entry),
            McpTarget::Direct { .. } => None,
        }
    }
}

/// The broker base `CapabilityClient::target_for` resolves against when a client has no broker of its own (fakes): a fixed,
/// unroutable name, so a test can assert the exact URL.
pub const DEFAULT_TARGET_BROKER_BASE: &str = "http://broker.invalid";

/// `<broker base>/<entry><endpoint path (default "/")><?query>`. Userinfo, port and fragment of `endpoint` never travel: the catalog
/// entry owns the authority. An entry id that is empty (a damaged stored manifest) or could change the path (`/ ? #`, whitespace) is
/// refused, so a hostile or damaged value can never address another broker route.
pub fn broker_url(broker_base: &str, entry: &str, endpoint: &str) -> anyhow::Result<String> {
    if entry.is_empty() || entry.chars().any(|c| matches!(c, '/' | '?' | '#') || c.is_whitespace()) {
        anyhow::bail!("the capability's upstream credential is empty or not a catalog entry id");
    }
    let url = reqwest::Url::parse(endpoint).map_err(|_| anyhow::anyhow!("the capability's endpoint is not a valid URL"))?;
    let mut out = format!("{}/{}{}", broker_base.trim_end_matches('/'), entry, url.path());
    if let Some(q) = url.query() {
        out.push('?');
        out.push_str(q);
    }
    Ok(out)
}

/// One tool a capability exposes via `tools/list`, forwarded unchanged —
/// same shape as `llm::ToolDef`, but kept as a separate type rather than
/// reused: `ToolDef` is Anthropic's wire vocabulary, this is MCP's, and
/// Task 4 is the place those two get reconciled (with qualification), not
/// this trait.
#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    /// The capability's OWN name, unqualified — never prefixed or
    /// namespaced here.
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    /// The listing's `title`, verbatim. An untrusted display hint.
    pub title: Option<String>,
    /// The listing's `outputSchema`, verbatim.
    pub output_schema: Option<serde_json::Value>,
    /// The listing's `annotations`, verbatim. Untrusted hints: no approval or parallelism decision reads them.
    pub annotations: Option<serde_json::Value>,
}

/// A tools listing plus whether it is the server's WHOLE listing. `complete` is `false` when a later page failed, the listing
/// deadline stopped it, the cursor was repeated or not a string, or the per-capability tool cap cut it off
/// (docs/specs/2026-11-09-v2-capability-tools.md section 6). The prober marks the recorded surface `partial` from it; the gateway's pin
/// check treats a missing tool as unverified.
#[derive(Debug, Clone, PartialEq)]
pub struct ListReport {
    pub tools: Vec<McpTool>,
    pub complete: bool,
}

/// The result of one `tools/call`. `content` is passed through unchanged —
/// MCP content blocks (text, image, resource, ...) are exactly what has to
/// go back to the model, so typing them here would only be a lossy round
/// trip through a second representation, the same reasoning `llm::Message`
/// uses for its own `content: serde_json::Value`.
#[derive(Debug, Clone, PartialEq)]
pub struct CallResult {
    pub content: serde_json::Value,
    pub is_error: bool,
    /// The result's `structuredContent`, verbatim (validated against the tool's `outputSchema` by `structured::finish`).
    pub structured_content: Option<serde_json::Value>,
}

/// A `tools/call` result plus the MCP `_meta` member it carried (G5b). `meta` is the whole `_meta` object,
/// unparsed: `task::meta` owns its meaning. `None` when the result had no `_meta`.
#[derive(Debug, Clone, PartialEq)]
pub struct CallOutcome {
    pub result: CallResult,
    pub meta: Option<serde_json::Value>,
}

/// Ceiling on a single capability response body.
///
/// The request timeout bounds how long a capability can hold the turn; this
/// bounds how much it can send while it does. Mirrors
/// `llm/anthropic.rs`'s `MAX_SSE_BUFFER_BYTES` and exists for the same
/// reason -- a T2 peer is semi-trusted, and a long-running coordinator
/// process should not grow without bound because one of them misbehaves.
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// `params._meta` key: the id of the turn making the call.
pub const META_TURN_ID: &str = "kubeclaw/turn_id";
/// `params._meta` key: the model's `tool_use` id for this call.
pub const META_TOOL_USE_ID: &str = "kubeclaw/tool_use_id";
/// `params._meta` key: the subagent run (`agent_run` id) an inner call belongs to. Absent on every call of an ordinary turn.
pub const META_AGENT_RUN_ID: &str = "kubeclaw/agent_run_id";
/// `params._meta` key: the response budget, in bytes, the capability should stay within.
pub const META_MAX_RESPONSE_BYTES: &str = "kubeclaw/max_response_bytes";
/// `params._meta` key: a JSON boolean, sent only to a capability that declares `uses.tasks`: `true` when a returned task handle
/// may start a task (a model turn outside any subagent run), `false` inside a run.
pub const META_TASKS_ALLOWED: &str = "kubeclaw/tasks_allowed";
/// Result `_meta` key: set by a capability when it truncated its response.
pub const META_TRUNCATED: &str = "kubeclaw/truncated";

/// Sensitive request header carrying the per-call broker token of a capability's `user_credentials` (forgejo #118).
pub const USER_CREDENTIALS_HEADER: &str = "x-kubeclaw-user-credentials";
/// `params._meta` key: `{"<service name>": "<broker origin>/s/<service uuid>"}` for the services the token carries.
pub const META_USER_SERVICES: &str = "kubeclaw/user_services";

/// The per-call user-credential broker token. Deliberately NOT `Clone`, `Display`, `Serialize` or `PartialEq`, and its `Debug`
/// is redacted: it travels beside (never inside) `CallContext`, which derives `Debug`/`Clone`/`PartialEq` and is recorded by
/// test fakes. Read it only through `expose` at the one place that writes the header.
pub struct UserCredentialToken(String);

impl UserCredentialToken {
    pub fn new(raw: String) -> Self {
        Self(raw)
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for UserCredentialToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// What the coordinator knows about one `tools/call`, sent to the capability as request `_meta`.
/// Every field is optional; callers that know nothing pass `CallContext::default()`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallContext {
    pub turn_id: Option<String>,
    pub tool_use_id: Option<String>,
    pub max_response_bytes: Option<usize>,
    /// Whether a task handle in the result may start a task; `None` (key absent) for a capability that does not declare `uses.tasks`.
    pub tasks_allowed: Option<bool>,
    /// The subagent run an inner call belongs to (`TurnContext::agent_run`), `None` outside a run.
    pub agent_run_id: Option<String>,
    /// Non-secret per-service broker URLs for the capability's `user_credentials` (never the token itself).
    pub user_services: std::collections::BTreeMap<String, String>,
    /// How long this `tools/call` may take (`effective_call_timeout`); `None` is the client's default request timeout. Never sent.
    pub call_timeout: Option<std::time::Duration>,
    /// The background run whose own task note receives progress the capability streams for this call; `None` drops progress. Never sent.
    pub progress_task: Option<uuid::Uuid>,
}

impl CallContext {
    /// The `params._meta` object, or `None` when no key applies.
    pub fn meta(&self) -> Option<serde_json::Value> {
        let mut m = serde_json::Map::new();
        if let Some(v) = self.turn_id.as_ref().filter(|v| !v.is_empty()) {
            m.insert(META_TURN_ID.into(), serde_json::Value::String(v.clone()));
        }
        if let Some(v) = self.tool_use_id.as_ref().filter(|v| !v.is_empty()) {
            m.insert(
                META_TOOL_USE_ID.into(),
                serde_json::Value::String(v.clone()),
            );
        }
        if let Some(v) = self.agent_run_id.as_ref().filter(|v| !v.is_empty()) {
            m.insert(META_AGENT_RUN_ID.into(), serde_json::Value::String(v.clone()));
        }
        if let Some(v) = self.max_response_bytes {
            m.insert(META_MAX_RESPONSE_BYTES.into(), serde_json::Value::from(v));
        }
        if let Some(v) = self.tasks_allowed {
            m.insert(META_TASKS_ALLOWED.into(), serde_json::Value::Bool(v));
        }
        if !self.user_services.is_empty() {
            m.insert(
                META_USER_SERVICES.into(),
                serde_json::json!(self.user_services),
            );
        }
        (!m.is_empty()).then_some(serde_json::Value::Object(m))
    }
}

/// `Some(N)` iff `meta[META_TRUNCATED]` is an object whose `omitted_bytes` is a non-negative integer.
pub fn truncation_omitted_bytes(meta: &serde_json::Value) -> Option<u64> {
    let t = meta.get(META_TRUNCATED)?;
    let n = t.get("omitted_bytes").and_then(serde_json::Value::as_u64);
    if n.is_none() {
        // Capability-controlled payload: log only its JSON type, never the value.
        let kind = match t {
            serde_json::Value::Null => "null",
            serde_json::Value::Bool(_) => "bool",
            serde_json::Value::Number(_) => "number",
            serde_json::Value::String(_) => "string",
            serde_json::Value::Array(_) => "array",
            serde_json::Value::Object(_) => "object",
        };
        tracing::debug!(
            json_type = kind,
            "malformed {META_TRUNCATED} marker ignored"
        );
    }
    n
}

/// The line appended to a result a capability reports it truncated.
pub fn truncation_text(omitted: u64) -> String {
    format!("[output truncated by the capability: {omitted} bytes omitted]")
}

/// Runs `call` for at most `timeout`: its error, or a typed `Timeout` `CapabilityError` when the time is up (the call is dropped).
pub async fn within<T>(timeout: std::time::Duration, call: impl std::future::Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    match tokio::time::timeout(timeout, call).await {
        Ok(r) => r,
        Err(_) => Err(mark_call_phase(CapabilityError::err(
            ErrorClass::Timeout,
            None,
            format!("capability call timed out after {} ms", timeout.as_millis()),
        ))),
    }
}

#[async_trait]
pub trait CapabilityClient: Send + Sync {
    /// The request timeout a call gets when nothing longer is declared: the `default` of `effective_call_timeout`.
    /// `HttpMcpClient` returns the timeout it was built with; fakes keep `CAPABILITY_CALL_TIMEOUT`.
    fn default_call_timeout(&self) -> std::time::Duration {
        CAPABILITY_CALL_TIMEOUT
    }

    /// `initialize` then `tools/list`. Called once per turn per capability.
    async fn list_tools(&self, endpoint: &str, token: &str) -> anyhow::Result<Vec<McpTool>>;

    /// `tools/call` with the capability's own unqualified tool name.
    async fn call_tool(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
        call: &CallContext,
    ) -> anyhow::Result<CallResult>;

    /// `call_tool` under a per-call `timeout` that replaces the client's own request timeout for this call (C10 D5: the gateway passes
    /// what is left of its `/mcp` deadline). A call that does not finish in time is dropped (the callee gets MCP `notifications/cancelled`)
    /// and fails with a typed `Timeout` error, the class a request timeout has.
    #[allow(clippy::too_many_arguments)]
    async fn call_tool_with_timeout(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
        call: &CallContext,
        timeout: std::time::Duration,
    ) -> anyhow::Result<CallResult> {
        within(timeout, self.call_tool(endpoint, token, tool, arguments, delegation, call)).await
    }

    /// `call_tool` that also returns the result's `_meta`. Only the TURN LOOP's capability arm calls it
    /// hooks and the gateway's nested `/mcp` calls keep `call_tool`, which drops `_meta`, so
    /// neither can start a task. The default has no `_meta`.
    #[allow(clippy::too_many_arguments)]
    async fn call_tool_with_meta(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
        user_credentials: Option<&UserCredentialToken>,
        call: &CallContext,
    ) -> anyhow::Result<CallOutcome> {
        let _ = user_credentials; // the default has no wire to put it on
        self.call_tool(endpoint, token, tool, arguments, delegation, call)
            .await
            .map(|result| CallOutcome { result, meta: None })
    }

    /// The transport for a capability with this `endpoint` and (optional) `upstream`. Callers resolve once and then use the `_at`
    /// methods; a `Broker` target needs NO identity token (callers pass `""`). Errors when the upstream cannot be resolved (a
    /// damaged stored value, or a client with no broker): the caller treats the capability as unavailable and never falls back
    /// to a direct dial.
    fn target_for(&self, endpoint: &str, upstream: Option<&Upstream>) -> anyhow::Result<McpTarget> {
        match upstream {
            None => Ok(McpTarget::direct(endpoint)),
            Some(u) => Ok(McpTarget::Broker {
                url: broker_url(DEFAULT_TARGET_BROKER_BASE, &u.credential, endpoint)?,
                entry: u.credential.clone(),
            }),
        }
    }

    /// `list_tools` against a resolved target. The default (fakes) calls `list_tools(target.url(), token)`.
    async fn list_tools_at(&self, target: &McpTarget, token: &str) -> anyhow::Result<Vec<McpTool>> {
        self.list_tools(target.url(), token).await
    }

    /// `list_tools_at` plus completeness. The default (fakes that implement only `list_tools`) dispatches a Direct target through
    /// `list_tools(endpoint, token)` and any other target through `list_tools_at`, and reports `complete: true`.
    async fn list_tools_report_at(&self, target: &McpTarget, token: &str) -> anyhow::Result<ListReport> {
        let tools = match target {
            McpTarget::Direct { endpoint } => self.list_tools(endpoint, token).await?,
            McpTarget::Broker { .. } => self.list_tools_at(target, token).await?,
        };
        Ok(ListReport { tools, complete: true })
    }

    /// `call_tool_with_meta` against a resolved target. The default (fakes) calls it with `target.url()` and passes every argument
    /// through unchanged, so a test fake sees exactly what the caller supplied.
    #[allow(clippy::too_many_arguments)]
    async fn call_tool_at(
        &self,
        target: &McpTarget,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
        user_credentials: Option<&UserCredentialToken>,
        call: &CallContext,
    ) -> anyhow::Result<CallOutcome> {
        self.call_tool_with_meta(target.url(), token, tool, arguments, delegation, user_credentials, call).await
    }

    /// Tells a capability that a task it reported ended WITHOUT its completion (`cancelled` or `timed_out`),
    /// best effort. `end_reason` and `actor` are the closed vocabularies of `task::cap_notice` (no
    /// identifier is added). The capability learns the rest from the 409 of a late completion. The default does nothing.
    async fn notify_task_ended(
        &self,
        endpoint: &str,
        token: &str,
        external_id: &str,
        status: &str,
        end_reason: &str,
        actor: &str,
    ) -> anyhow::Result<()> {
        let _ = (endpoint, token, external_id, status, end_reason, actor);
        Ok(())
    }
}

/// Optional PEM bundle of extra CA roots for capability endpoints (G6a, spec §11). Built-in roots stay enabled; the
/// bundle is global (any listed CA can vouch for any capability host, R212).
pub const CA_BUNDLE_ENV: &str = "KUBECLAW_CAPABILITY_CA_BUNDLE";

/// Reads the bundle once at startup. Unreadable, not PEM, an invalid certificate or ZERO certificates is an error that
/// names the variable and the path: never ignored, never a silent fallback to system roots only.
pub fn load_extra_roots(path: &std::path::Path) -> anyhow::Result<Vec<reqwest::Certificate>> {
    let pem = std::fs::read(path)
        .map_err(|e| anyhow::anyhow!("{CA_BUNDLE_ENV}: cannot read {}: {e}", path.display()))?;
    let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| {
        anyhow::anyhow!(
            "{CA_BUNDLE_ENV}: {} is not a valid PEM certificate bundle: {e}",
            path.display()
        )
    })?;
    if certs.is_empty() {
        anyhow::bail!(
            "{CA_BUNDLE_ENV}: {} contains no certificates",
            path.display()
        );
    }
    // `from_pem_bundle` only base64-decodes: a CERTIFICATE block holding garbage DER would load here and then PANIC in
    // `with_extra_roots`' `.build().expect(..)` with no variable or path named. Prove each one is usable NOW.
    for cert in &certs {
        reqwest::Client::builder().tls_built_in_native_certs(false)
            .add_root_certificate(cert.clone())
            .build()
            .map_err(|e| {
                anyhow::anyhow!(
                    "{CA_BUNDLE_ENV}: {} holds a certificate that cannot be used as a root: {e}",
                    path.display()
                )
            })?;
    }
    Ok(certs)
}

/// One notification a fake capability received: `(endpoint, bearer token, external_id, status)`.
pub type TaskNotice = (String, String, String, String);

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn call_tool_with_timeout_ends_a_slow_call_as_a_typed_timeout_and_lets_a_fast_one_through() {
        use crate::capability::fake::FakeCapability;
        let result = CallResult { content: serde_json::json!([]), is_error: false, structured_content: None };
        let fake = FakeCapability::new(Vec::new(), std::collections::HashMap::from([("t".to_string(), result)]))
            .with_delay("http://slow/mcp", Duration::from_secs(30));
        let ctx = CallContext::default();
        let started = std::time::Instant::now();
        let e = fake
            .call_tool_with_timeout("http://slow/mcp", "tok", "t", serde_json::json!({}), None, &ctx, Duration::from_millis(100))
            .await
            .expect_err("a call slower than its timeout fails");
        assert!(started.elapsed() < Duration::from_secs(5), "ended at the per-call timeout, not the callee's pace");
        assert_eq!(classify(&e).map(|c| c.0), Some(ErrorClass::Timeout), "{e}");
        let ok = fake
            .call_tool_with_timeout("http://fast/mcp", "tok", "t", serde_json::json!({}), None, &ctx, Duration::from_secs(5))
            .await;
        assert!(ok.is_ok(), "a call inside its timeout is unchanged: {ok:?}");
    }

    #[test]
    fn broker_url_joins_the_base_the_entry_and_the_endpoint_path_and_query() {
        let j = |base: &str, entry: &str, ep: &str| broker_url(base, entry, ep).unwrap();
        assert_eq!(j("http://broker:8443", "mcp-static", "https://mcp.example.com/v1/mcp"), "http://broker:8443/mcp-static/v1/mcp");
        assert_eq!(j("http://broker:8443/", "mcp-static", "https://mcp.example.com/v1/mcp"), "http://broker:8443/mcp-static/v1/mcp", "a trailing slash on the base");
        assert_eq!(j("http://broker:8443", "e", "https://mcp.example.com"), "http://broker:8443/e/", "no path -> root");
        assert_eq!(j("http://broker:8443", "e", "https://mcp.example.com/"), "http://broker:8443/e/");
        assert_eq!(j("http://broker:8443", "e", "https://mcp.example.com/a/b?k=1&z=%20"), "http://broker:8443/e/a/b?k=1&z=%20");
        assert_eq!(j("http://broker:8443", "e", "https://u:p@mcp.example.com:8443/m#frag"), "http://broker:8443/e/m", "userinfo, port and fragment never travel");
        for bad in ["", "a/b", "a?b", "a#b", "a b", "a\tb"] {
            assert!(broker_url("http://broker:8443", bad, "https://x/m").is_err(), "{bad:?}");
        }
        assert!(broker_url("http://broker:8443", "e", "not a url").is_err());
    }

    #[test]
    fn mcp_target_accessors() {
        let d = McpTarget::direct("http://c:8080/mcp");
        assert_eq!((d.url(), d.is_broker(), d.entry()), ("http://c:8080/mcp", false, None));
        let b = McpTarget::Broker { url: "http://broker/e/m".into(), entry: "e".into() };
        assert_eq!((b.url(), b.is_broker(), b.entry()), ("http://broker/e/m", true, Some("e")));
    }

    #[test]
    fn call_context_meta_renders_only_known_keys() {
        let all = CallContext {
            turn_id: Some("t1".into()),
            tool_use_id: Some("toolu_1".into()),
            max_response_bytes: Some(1234),
            ..Default::default()
        };
        assert_eq!(
            all.meta().unwrap(),
            serde_json::json!({
                "kubeclaw/turn_id": "t1", "kubeclaw/tool_use_id": "toolu_1", "kubeclaw/max_response_bytes": 1234
            })
        );
        let turn_only = CallContext {
            turn_id: Some("t1".into()),
            ..Default::default()
        };
        assert_eq!(
            turn_only.meta().unwrap(),
            serde_json::json!({"kubeclaw/turn_id": "t1"})
        );
        assert_eq!(CallContext::default().meta(), None);
        let empty = CallContext {
            turn_id: Some(String::new()),
            tool_use_id: Some(String::new()),
            max_response_bytes: Some(5),
            ..Default::default()
        };
        assert_eq!(
            empty.meta().unwrap(),
            serde_json::json!({"kubeclaw/max_response_bytes": 5}),
            "empty ids are omitted, never sent as empty"
        );
        let only_empty = CallContext {
            turn_id: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(only_empty.meta(), None);
    }

    #[test]
    fn meta_carries_tasks_allowed_only_when_set() {
        assert_eq!(META_TASKS_ALLOWED, "kubeclaw/tasks_allowed");
        assert_eq!(CallContext::default().meta(), None);
        let t = CallContext { tasks_allowed: Some(true), ..Default::default() };
        assert_eq!(t.meta(), Some(serde_json::json!({META_TASKS_ALLOWED: true})));
        let f = CallContext { tasks_allowed: Some(false), ..Default::default() };
        assert_eq!(f.meta(), Some(serde_json::json!({META_TASKS_ALLOWED: false})));
        let all = CallContext {
            turn_id: Some("t1".into()),
            tool_use_id: Some("u1".into()),
            max_response_bytes: Some(10),
            agent_run_id: Some("r1".into()),
            tasks_allowed: Some(false),
            ..Default::default()
        };
        assert_eq!(
            all.meta(),
            Some(serde_json::json!({
                META_TURN_ID: "t1", META_TOOL_USE_ID: "u1", META_AGENT_RUN_ID: "r1",
                META_MAX_RESPONSE_BYTES: 10, META_TASKS_ALLOWED: false
            }))
        );
    }

    #[test]
    fn meta_carries_the_agent_run_id_only_inside_a_run() {
        assert_eq!(META_AGENT_RUN_ID, "kubeclaw/agent_run_id");
        let inside = CallContext { turn_id: Some("t1".into()), agent_run_id: Some("run-1".into()), ..Default::default() };
        assert_eq!(inside.meta().unwrap(), serde_json::json!({"kubeclaw/turn_id": "t1", "kubeclaw/agent_run_id": "run-1"}));
        let outside = CallContext { turn_id: Some("t1".into()), ..Default::default() };
        assert_eq!(outside.meta().unwrap(), serde_json::json!({"kubeclaw/turn_id": "t1"}), "an ordinary call has no such key");
        let empty = CallContext { agent_run_id: Some(String::new()), ..Default::default() };
        assert_eq!(empty.meta(), None, "an empty id is omitted, like the other ids");
    }

    #[test]
    fn meta_carries_user_services_only_when_set() {
        assert_eq!(CallContext::default().meta(), None, "empty map adds no key");
        let c = CallContext {
            user_services: std::collections::BTreeMap::from([
                (
                    "jira".to_string(),
                    "http://broker.ns.svc:8443/s/22".to_string(),
                ),
                (
                    "github".to_string(),
                    "http://broker.ns.svc:8443/s/11".to_string(),
                ),
            ]),
            ..Default::default()
        };
        assert_eq!(
            c.meta().unwrap(),
            serde_json::json!({META_USER_SERVICES: {
                "github": "http://broker.ns.svc:8443/s/11",
                "jira": "http://broker.ns.svc:8443/s/22"
            }})
        );
        assert_eq!(META_USER_SERVICES, "kubeclaw/user_services");
        assert_eq!(USER_CREDENTIALS_HEADER, "x-kubeclaw-user-credentials");
    }

    #[test]
    fn user_credential_token_debug_is_redacted() {
        let t = UserCredentialToken::new("eyJ.SECRET.sig".to_string());
        assert_eq!(t.expose(), "eyJ.SECRET.sig");
        for text in [
            format!("{t:?}"),
            format!("{:?}", Some(&t)),
            format!("{:#?}", vec![&t]),
        ] {
            assert!(
                text.contains("<redacted>") && !text.contains("SECRET"),
                "{text}"
            );
        }
    }

    #[test]
    fn truncation_omitted_bytes_accepts_only_a_non_negative_integer() {
        let m = |v: serde_json::Value| serde_json::json!({ "kubeclaw/truncated": v });
        assert_eq!(
            truncation_omitted_bytes(&m(serde_json::json!({"omitted_bytes": 123}))),
            Some(123)
        );
        assert_eq!(
            truncation_omitted_bytes(&m(serde_json::json!({"omitted_bytes": 0}))),
            Some(0)
        );
        for bad in [
            m(serde_json::json!({"omitted_bytes": -1})),
            m(serde_json::json!({"omitted_bytes": 1.5})),
            m(serde_json::json!({"omitted_bytes": "7"})),
            m(serde_json::json!({})),
            m(serde_json::json!(5)),
            m(serde_json::Value::Null),
            serde_json::json!({}),
        ] {
            assert_eq!(truncation_omitted_bytes(&bad), None, "{bad}");
        }
        assert_eq!(
            truncation_text(123),
            "[output truncated by the capability: 123 bytes omitted]"
        );
    }

    #[test]
    fn key_constants_spell_the_documented_keys() {
        assert_eq!(META_TURN_ID, "kubeclaw/turn_id");
        assert_eq!(META_TOOL_USE_ID, "kubeclaw/tool_use_id");
        assert_eq!(META_MAX_RESPONSE_BYTES, "kubeclaw/max_response_bytes");
        assert_eq!(META_TRUNCATED, "kubeclaw/truncated");
    }

    #[test]
    fn error_class_codes_table() {
        use ErrorClass::*;
        for (class, status, want) in [
            (ConnectRefused, None, "connect_refused"),
            (Dns, None, "dns"),
            (Timeout, None, "timeout"),
            (Tls, None, "tls"),
            (Connection, None, "connection"),
            (Http5xx, Some(503), "http_503"),
            (Http5xx, Some(500), "http_500"),
            (Http4xx, Some(401), "http_401"),
            (Http4xx, Some(404), "http_404"),
            (InvalidResponse, None, "invalid_response"),
            (InvalidResponse, Some(302), "http_302"),
            (McpError, None, "mcp_error"),
            (Unclassified, None, "error"),
            (Http5xx, None, "http_error"),
        ] {
            assert_eq!(class.code(status), want, "{class:?} {status:?}");
        }
    }

    #[test]
    fn every_error_class_code_matches_the_stored_vocabulary() {
        use ErrorClass::*;
        let classes = [
            ConnectRefused,
            Dns,
            Timeout,
            Tls,
            Connection,
            Http5xx,
            InvalidResponse,
            Http4xx,
            McpError,
            Unclassified,
        ];
        for class in classes {
            for status in std::iter::once(None).chain((100u16..=599).map(Some)) {
                let code = class.code(status);
                assert!(
                    code.len() <= 256 && !code.is_empty(),
                    "{class:?} {status:?}: {code:?}"
                );
                assert!(
                    code.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                    "{class:?} {status:?} -> {code:?} is outside ^[a-z0-9_]+$ (the DB CHECK)"
                );
            }
        }
    }

    #[test]
    fn only_the_user_specific_classes_do_not_advance() {
        use ErrorClass::*;
        for c in [
            ConnectRefused,
            Dns,
            Timeout,
            Tls,
            Connection,
            Http5xx,
            InvalidResponse,
        ] {
            assert!(c.advances(), "{c:?} is transport-level");
        }
        for c in [Http4xx, McpError] {
            assert!(
                !c.advances(),
                "{c:?} is user-specific and must never hide a capability"
            );
        }
    }

    #[test]
    fn classify_reads_the_typed_error_through_context_and_display_is_the_message_only() {
        let e = CapabilityError::err(
            ErrorClass::Http5xx,
            Some(503),
            "capability at http://x answered HTTP 503",
        );
        assert_eq!(
            e.to_string(),
            "capability at http://x answered HTTP 503",
            "SD1: Display is the message"
        );
        assert_eq!(classify(&e), Some((ErrorClass::Http5xx, Some(503))));
        let wrapped = e.context("hook kubeclaw/on_turn_pre on capability 'x' failed");
        assert_eq!(
            classify(&wrapped),
            Some((ErrorClass::Http5xx, Some(503))),
            "context must not hide the class"
        );
        assert_eq!(
            classify(&anyhow::anyhow!("untyped")),
            None,
            "an untyped error is unclassified (SD2)"
        );
    }

    struct Plain;

    #[async_trait]
    impl CapabilityClient for Plain {
        async fn list_tools(&self, _endpoint: &str, _token: &str) -> anyhow::Result<Vec<McpTool>> {
            Ok(vec![])
        }
        async fn call_tool(
            &self,
            _endpoint: &str,
            _token: &str,
            _tool: &str,
            _arguments: serde_json::Value,
            _delegation: Option<&str>,
            _call: &CallContext,
        ) -> anyhow::Result<CallResult> {
            Ok(CallResult {
                content: serde_json::json!([{"type": "text", "text": "plain"}]),
                is_error: false, structured_content: None,
            })
        }
    }

    #[tokio::test]
    async fn the_default_call_tool_with_meta_returns_the_plain_result_and_no_meta() {
        let out = Plain
            .call_tool_with_meta(
                "e",
                "t",
                "x",
                serde_json::json!({}),
                None,
                None,
                &CallContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(out.result.content[0]["text"], "plain");
        assert_eq!(
            out.meta, None,
            "a client that never heard of _meta can never start a task"
        );
    }

    #[test]
    fn delegation_ttl_is_the_call_timeout_plus_five_seconds() {
        assert_eq!(CAPABILITY_CALL_TIMEOUT, Duration::from_secs(120));
        assert_eq!(delegation_ttl(), Duration::from_secs(125));
    }

    #[test]
    fn delegation_ttl_for_is_the_timeout_plus_five() {
        assert_eq!(delegation_ttl_for(Duration::from_secs(600)), Duration::from_secs(605));
        assert_eq!(delegation_ttl_for(Duration::from_millis(300)), Duration::from_millis(5300));
        assert_eq!(delegation_ttl_for(CAPABILITY_CALL_TIMEOUT), delegation_ttl());
    }

    #[test]
    fn effective_call_timeout_table() {
        let s = Duration::from_secs;
        let ms = Duration::from_millis;
        let t = |declared: Option<u64>, ceiling: u64, left: Option<u64>| {
            effective_call_timeout(declared.map(s), s(ceiling), s(120), left.map(s))
        };
        assert_eq!(t(None, 300, None), s(120), "nothing declared keeps the default");
        assert_eq!(t(Some(60), 300, None), s(60));
        assert_eq!(t(Some(120), 300, None), s(120));
        assert_eq!(t(Some(200), 300, None), s(200), "no time bound known");
        assert_eq!(t(Some(200), 300, Some(50)), s(120), "a short `left` keeps the default, never below");
        assert_eq!(t(Some(200), 300, Some(150)), s(150));
        assert_eq!(t(Some(3600), 120, None), s(120));
        assert_eq!(t(Some(200), 100, None), s(100), "a ceiling below the default shortens it");
        assert_eq!(t(Some(200), 300, Some(0)), s(120));
        assert_eq!(t(Some(60), 300, Some(5)), s(60), "a non-extended call is never clamped");
        // scaled default
        assert_eq!(effective_call_timeout(None, s(3), ms(300), None), ms(300));
        assert_eq!(effective_call_timeout(Some(s(3)), s(10), ms(300), None), s(3));
        assert_eq!(effective_call_timeout(Some(s(3)), s(10), ms(300), Some(s(1))), s(1));
        assert_eq!(effective_call_timeout(Some(s(3)), s(10), ms(300), Some(ms(100))), ms(300));
        assert_eq!(effective_call_timeout(Some(s(30)), s(10), ms(300), None), s(10));
    }

    #[test]
    fn call_context_meta_excludes_timeout_and_progress_task() {
        let plain = CallContext { turn_id: Some("t".into()), ..CallContext::default() };
        let with = CallContext {
            call_timeout: Some(Duration::from_secs(300)),
            progress_task: Some(uuid::Uuid::new_v4()),
            ..plain.clone()
        };
        assert_eq!(with.meta(), plain.meta());
        assert_eq!(CallContext { call_timeout: Some(Duration::from_secs(1)), ..CallContext::default() }.meta(), None);
    }
}

#[cfg(test)]
mod ca_bundle_tests {
    use super::*;

    fn cert_pem(name: &str) -> String {
        let rcgen::CertifiedKey { cert, .. } =
            rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
        cert.pem()
    }

    fn write(dir: &tempfile::TempDir, name: &str, text: &str) -> std::path::PathBuf {
        let p = dir.path().join(name);
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn load_extra_roots_table() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (cert_pem("a.test"), cert_pem("b.test"));
        let key_only = "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n";
        assert_eq!(
            load_extra_roots(&write(&dir, "one.pem", &one))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            load_extra_roots(&write(&dir, "two.pem", &format!("{one}{two}")))
                .unwrap()
                .len(),
            2
        );
        for (what, path) in [
            ("missing file", dir.path().join("nope.pem")),
            ("empty file", write(&dir, "empty.pem", "")),
            (
                "garbage text",
                write(&dir, "garbage.pem", "this is not pem at all"),
            ),
            ("a private key only", write(&dir, "key.pem", key_only)),
            ("whitespace only", write(&dir, "ws.pem", "\n\n  \n")),
            ("a directory", dir.path().to_path_buf()),
            // valid base64, not DER: only the throwaway client build catches it
            (
                "a CERTIFICATE block with garbage DER",
                write(
                    &dir,
                    "der.pem",
                    "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
                ),
            ),
        ] {
            let err = load_extra_roots(&path).expect_err(what).to_string();
            assert!(
                err.contains(CA_BUNDLE_ENV),
                "{what}: the error must name the variable: {err}"
            );
            assert!(
                err.contains(&path.display().to_string()),
                "{what}: and the path: {err}"
            );
        }
        // Trailing garbage after valid certificates: the certificates still load (the PEM reader ignores non-PEM text
        // between and after blocks), exactly as `openssl` does; documented rather than refused.
        assert_eq!(
            load_extra_roots(&write(
                &dir,
                "trail.pem",
                &format!("{one}\ntrailing text\n")
            ))
            .unwrap()
            .len(),
            1
        );
        // A PEM block that is not valid base64/DER is refused, not skipped.
        let broken = "-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n";
        assert!(load_extra_roots(&write(&dir, "broken.pem", broken)).is_err());
    }

    #[tokio::test]
    async fn the_report_default_wraps_list_tools_for_a_fake_that_implements_only_that() {
        // A fake with only `list_tools` (and the mandatory `call_tool`) keeps working: Direct goes through `list_tools(endpoint)`.
        let fake = crate::capability::fake::FakeCapability::new(
            vec![McpTool { name: "a".into(), description: "d".into(), input_schema: serde_json::json!({}), title: None, output_schema: None, annotations: None }],
            std::collections::HashMap::new(),
        );
        let r = fake.list_tools_report_at(&McpTarget::direct("http://cap/mcp"), "tok").await.unwrap();
        assert_eq!((r.tools.len(), r.complete), (1, true));
        assert_eq!(fake.calls(), vec![("http://cap/mcp".to_string(), "tok".to_string(), String::new())], "dispatched through list_tools(endpoint, token)");
        // A Broker target goes through `list_tools_at`, whose default calls `list_tools(target.url())`.
        let broker = McpTarget::Broker { url: "http://broker.invalid/e/mcp".into(), entry: "e".into() };
        let r = fake.list_tools_report_at(&broker, "").await.unwrap();
        assert!(r.complete);
        assert_eq!(fake.calls().last().unwrap().0, "http://broker.invalid/e/mcp");
        // An error propagates.
        let down = crate::capability::fake::FakeCapability::unreachable();
        assert!(down.list_tools_report_at(&McpTarget::direct("http://x"), "t").await.is_err());
    }
}
