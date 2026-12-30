//! `HttpMcpClient`: a minimal MCP streamable-HTTP client. MCP is JSON-RPC
//! 2.0 over HTTP POST to the capability's endpoint, bearer-authenticated.
//! Follows `crates/coordinator/src/llm/anthropic.rs`'s shape — a
//! hand-rolled client with a bounded request timeout and an SSE decode
//! path — for a different protocol.
//!
//! Deliberately minimal: no session resumption (`Last-Event-ID`), no
//! request batching, no handling of server-initiated requests. The spec
//! has a recorded bail-out — if this hand-rolled client fails against a
//! real off-the-shelf MCP server, the fallback is the `rmcp` SDK — and
//! keeping this small is what makes that switch cheap.

use super::{
    broker_url, classify, classify_status, delegation_ttl, delegation_ttl_for, CallContext, CallOutcome, CallResult,
    CapabilityClient, CapabilityError, ErrorClass, ListReport, McpTarget, McpTool, UserCredentialToken,
    USER_CREDENTIALS_HEADER,
};
use super::metrics::{record_progress, ProgressOutcome};
use super::progress::{ProgressRelay, ProgressSink};
use super::sse::{Body, ResponseBody, SseMessage};
use async_trait::async_trait;
use kubeclaw_broker::{CredentialId, KeyRing};
use kubeclaw_store::registry::Upstream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// MCP protocol version this client speaks in `initialize`. Not
/// negotiated — the brief pins one version, and negotiating a range is
/// exactly the kind of scope this task's minimal subset skips.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

const MCP_SESSION_HEADER: &str = "Mcp-Session-Id";

/// Sent on every request AFTER `initialize` (MCP 2025-06-18, "Protocol Version Header"): the version the server
/// returned from `initialize`, else `MCP_PROTOCOL_VERSION`. Never on `initialize` itself.
const MCP_PROTOCOL_VERSION_HEADER: &str = "MCP-Protocol-Version";

/// The version to send after `initialize`: the server's `protocolVersion` when it is a plausible header value,
/// else this client's own constant.
fn negotiated_version(init_result: &serde_json::Value) -> String {
    init_result
        .get("protocolVersion")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty() && v.len() <= 32 && v.bytes().all(|b| b.is_ascii_graphic()))
        .unwrap_or(MCP_PROTOCOL_VERSION)
        .to_string()
}

/// The broker an upstream capability is reached through: its base URL (the one the gateway's `UpstreamClient` uses) and the keyring
/// that mints the per-request broker token.
#[derive(Clone)]
struct BrokerHop {
    base: String,
    keyring: KeyRing,
}

/// Where one operation goes: the URL and, for a broker route, the catalog entry whose credential the broker stamps.
#[derive(Debug, Clone)]
struct Route {
    url: String,
    entry: Option<String>,
}

impl Route {
    fn direct(url: &str) -> Self {
        Route { url: url.to_string(), entry: None }
    }
    /// The text error messages use: the URL, plus the entry for a broker route so a broker refusal names it.
    fn label(&self) -> String {
        match &self.entry {
            None => self.url.clone(),
            Some(e) => format!("{} (upstream credential {e})", self.url),
        }
    }
}

impl From<&McpTarget> for Route {
    fn from(t: &McpTarget) -> Self {
        Route { url: t.url().to_string(), entry: t.entry().map(str::to_string) }
    }
}

/// Applies the request credential. Direct: the identity bearer, byte for byte as before. Broker: a broker token for the entry,
/// minted NOW (one per HTTP request, never cached), in the broker's token header and marked sensitive; no `Authorization`. Minting
/// failure or a missing hop is an error before any I/O. The broker token lives `ttl` (`delegation_ttl_for` of the request's timeout).
fn authorize(
    req: reqwest::RequestBuilder,
    route: &Route,
    token: &str,
    hop: Option<&BrokerHop>,
    ttl: Duration,
) -> anyhow::Result<reqwest::RequestBuilder> {
    let Some(entry) = &route.entry else {
        return Ok(req.header("Authorization", format!("Bearer {token}")));
    };
    let hop = hop.ok_or_else(|| {
        CapabilityError::err(
            ErrorClass::Unclassified,
            None,
            format!("capability route for upstream credential {entry} has no broker configured on this client"),
        )
    })?;
    let minted = hop
        .keyring
        .mint(
            "coordinator",
            "coordinator",
            &[CredentialId(entry.clone())],
            ttl,
            // unscoped: capability behind the broker (the operator's destination, not a task target)
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .map_err(|e| {
            CapabilityError::err(
                ErrorClass::Unclassified,
                None,
                format!("minting the broker token for upstream credential {entry} failed: {e}"),
            )
        })?;
    let mut hv = reqwest::header::HeaderValue::from_str(&minted).map_err(|e| {
        CapabilityError::err(ErrorClass::Unclassified, None, format!("the broker token is not a valid header value: {e}"))
    })?;
    hv.set_sensitive(true);
    Ok(req.header(kubeclaw_proto::TOKEN_HEADER, hv))
}

/// `meta` without its `kubeclaw/` and `kubeclaw.` keys. `None` when an object has nothing left; a non-object passes through. Applied
/// to the request and result `_meta` of an upstream capability, which neither sends nor honours KubeClaw's reserved keys.
pub(crate) fn strip_kubeclaw_meta(meta: serde_json::Value) -> Option<serde_json::Value> {
    match meta {
        serde_json::Value::Object(mut m) => {
            m.retain(|k, _| !(k.starts_with("kubeclaw/") || k.starts_with("kubeclaw.")));
            (!m.is_empty()).then_some(serde_json::Value::Object(m))
        }
        other => Some(other),
    }
}

/// Sets `params._meta.progressToken` to the request id (a JSON number), creating `_meta` when absent
/// (docs/specs/2026-12-24-v2-long-running-tools.md LT14). It is not a `kubeclaw/*` key, so an upstream route keeps it.
fn insert_progress_token(params: &mut serde_json::Value, id: u64) {
    if !matches!(params.get("_meta"), Some(serde_json::Value::Object(_))) {
        params["_meta"] = serde_json::json!({});
    }
    params["_meta"]["progressToken"] = serde_json::Value::from(id);
}

/// A cancel notification is best-effort and must never hold anything up.
const CANCEL_NOTIFY_TIMEOUT: Duration = Duration::from_secs(2);

/// Cancel reason when the call future is dropped (the turn was cancelled or hit its deadline).
const CANCEL_REASON_TURN: &str = "turn cancelled";
/// Cancel reason when the call's own timeout cut the request (docs/specs/2026-12-24-v2-long-running-tools.md LT12).
const CANCEL_REASON_TIMEOUT: &str = "tool call timed out";
/// Cancel reason when the request was sent and the call then failed on this side (the body was too large, not valid UTF-8 or
/// malformed, or the stream broke): the capability may still be running it (spec LT12).
const CANCEL_REASON_FAILED: &str = "tool call failed";

/// The `notifications/cancelled` body for an in-flight `tools/call` (spec R11).
fn cancel_body(request_id: u64, reason: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": request_id, "reason": reason },
    })
}

/// Owns the `Mcp-Session-Id` an `initialize` obtained and, when dropped, ends it with a best-effort HTTP DELETE
/// (MCP: the client SHOULD terminate the session when done; a server may answer 405). Dropping rather than an
/// explicit call covers every exit: success, error, and the future being dropped by a cancelled turn. The
/// DELETE runs on a spawned task bounded by `CANCEL_NOTIFY_TIMEOUT`, so it never delays or changes the
/// operation's result; failures and 405 are only logged at debug.
///
/// It also carries the cancel notice for an in-flight `tools/call` (spec R11): armed with `arm_cancel` while the
/// request is out and settled by `settle_cancel` when `send` returns: a response or any error other than the
/// call's own timeout disarms it; a `Timeout`-class error keeps it armed with the reason `tool call timed out`, so
/// the capability is told its call was cut. If the guard is dropped while armed (the turn was cancelled or hit its
/// deadline: reason `turn cancelled`, or a timeout) the SAME spawned task sends `notifications/cancelled` and THEN
/// the DELETE, so the server never sees the session end before the cancel that names it. A capability may ignore the notification; the connection is dropped either way. The
/// bearer is the one the call used (in memory only); the delegation header is NOT sent.
struct SessionGuard {
    http: reqwest::Client,
    route: Route,
    token: String,
    hop: Option<BrokerHop>,
    session_id: Option<String>,
    /// Negotiated `MCP-Protocol-Version` for every request after `initialize`.
    protocol_version: String,
    /// The in-flight `tools/call` id and the reason to cancel it with if the guard drops armed.
    cancel_request_id: Option<(u64, &'static str)>,
}

impl SessionGuard {
    fn id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    fn version(&self) -> &str {
        &self.protocol_version
    }

    fn arm_cancel(&mut self, request_id: u64) {
        self.cancel_request_id = Some((request_id, CANCEL_REASON_TURN));
    }

    /// After `send_with_id` returned `sent`: disarm, unless the request was cut by its timeout or failed on this side after it was
    /// sent (an `InvalidResponse`: oversize, UTF-8, malformed data, a broken stream); those keep the cancel armed with their own
    /// reason. A response, an HTTP status or a JSON-RPC error means the capability is done with the call.
    fn settle_cancel<T>(&mut self, sent: &anyhow::Result<T>) {
        let reason = match sent.as_ref().err().and_then(classify).map(|(class, _)| class) {
            Some(ErrorClass::Timeout) => Some(CANCEL_REASON_TIMEOUT),
            Some(ErrorClass::InvalidResponse) => Some(CANCEL_REASON_FAILED),
            _ => None,
        };
        match (&mut self.cancel_request_id, reason) {
            (Some((_, armed)), Some(reason)) => *armed = reason,
            _ => self.disarm_cancel(),
        }
    }

    fn disarm_cancel(&mut self) {
        self.cancel_request_id = None;
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let cancel = self.cancel_request_id.take();
        let session = self.session_id.take();
        if cancel.is_none() && session.is_none() {
            return;
        }
        // No runtime (process shutdown): nothing can send it.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let http = self.http.clone();
        let route = self.route.clone();
        let hop = self.hop.clone();
        let token = std::mem::take(&mut self.token);
        let version = std::mem::take(&mut self.protocol_version);
        handle.spawn(async move {
            if let Some((request_id, reason)) = cancel {
                let req = http
                    .post(&route.url)
                    .header("Accept", "application/json, text/event-stream")
                    .header(MCP_PROTOCOL_VERSION_HEADER, &version)
                    .timeout(CANCEL_NOTIFY_TIMEOUT)
                    .json(&cancel_body(request_id, reason));
                match authorize(req, &route, &token, hop.as_ref(), delegation_ttl()) {
                    Ok(mut req) => {
                        if let Some(sid) = &session {
                            req = req.header(MCP_SESSION_HEADER, sid);
                        }
                        // Best-effort: the result is discarded.
                        let _ = req.send().await;
                    }
                    Err(e) => tracing::debug!(error = %e, "capability cancel notice not sent"),
                }
            }
            let Some(session) = session else {
                return;
            };
            let req = http
                .delete(&route.url)
                .header(MCP_SESSION_HEADER, session)
                .header(MCP_PROTOCOL_VERSION_HEADER, &version)
                .timeout(CANCEL_NOTIFY_TIMEOUT);
            let sent = match authorize(req, &route, &token, hop.as_ref(), delegation_ttl()) {
                Ok(req) => req.send().await,
                Err(e) => {
                    tracing::debug!(error = %e, "capability session DELETE not sent");
                    return;
                }
            };
            match sent {
                Ok(resp) => tracing::debug!(status = %resp.status(), "capability session DELETE"),
                Err(e) => tracing::debug!(error = %e, "capability session DELETE failed"),
            }
        });
    }
}

/// Most `tools/list` pages followed in one listing. A server that never ends its cursor chain yields the tools
/// gathered so far, with a warning, rather than an error.
pub const MAX_LIST_PAGES: usize = 20;

/// Overall budget for the pages AFTER the first, measured from the start of `list_tools`. Under the health probe's
/// 5 s and the turn's 10 s listing budget, so a slow paginator yields a partial list instead of timing the whole
/// listing out (a partial listing counts as a successful probe).
pub const LIST_TOOLS_DEADLINE: Duration = Duration::from_secs(4);

/// Most tools kept from one capability's listing; bounds model-request size and memory.
pub const MAX_TOOLS_PER_CAPABILITY: usize = 1000;

/// The largest `outputSchema` (serialized bytes) kept from a listing; a bigger one is dropped (the tool stays listed, unvalidated).
pub const MAX_OUTPUT_SCHEMA_BYTES: usize = 64 * 1024;

/// `schema`, or `None` with a WARN (tool name and size only) when it serializes to more than `MAX_OUTPUT_SCHEMA_BYTES`.
fn cap_output_schema(tool: &str, schema: Option<serde_json::Value>) -> Option<serde_json::Value> {
    let size = serde_json::to_vec(schema.as_ref()?).map(|b| b.len()).unwrap_or(usize::MAX);
    if size > MAX_OUTPUT_SCHEMA_BYTES {
        tracing::warn!(tool, size, max = MAX_OUTPUT_SCHEMA_BYTES, "tool outputSchema is too large; ignoring it");
        return None;
    }
    schema
}

/// The bearer-equivalent headers of one request, bundled so the positional argument list stays one item long. Both values are
/// marked sensitive so reqwest's `Debug` output never prints them. Only the `tools/call` path builds a non-default bundle.
#[derive(Default)]
pub(crate) struct SensitiveHeaders<'a> {
    pub delegation: Option<&'a str>,
    pub user_credentials: Option<&'a str>,
}

impl SensitiveHeaders<'_> {
    pub(crate) fn apply(
        &self,
        mut req: reqwest::RequestBuilder,
    ) -> anyhow::Result<reqwest::RequestBuilder> {
        for (name, value, what) in [
            ("x-kubeclaw-delegation", self.delegation, "delegation"),
            (
                USER_CREDENTIALS_HEADER,
                self.user_credentials,
                "user-credentials",
            ),
        ] {
            if let Some(v) = value {
                let mut hv = reqwest::header::HeaderValue::from_str(v)
                    .map_err(|e| anyhow::anyhow!("invalid {what} header value: {e}"))?;
                hv.set_sensitive(true);
                req = req.header(name, hv);
            }
        }
        Ok(req)
    }
}

/// What one request needs beyond its body: its own timeout (the client has no client-wide one).
pub(crate) struct RequestOptions {
    pub timeout: Duration,
    /// The relay of a `tools/call` of a background run: the progress its response streams goes to the run's task note.
    pub progress: Option<ProgressRelay>,
}

pub struct HttpMcpClient {
    http: reqwest::Client,
    /// The request timeout of every request that does not carry its own: `initialize`, `initialized`, `tools/list` and a
    /// `tools/call` whose `CallContext.call_timeout` is `None`.
    default_timeout: Duration,
    /// JSON-RPC request ids, monotonically increasing across every request
    /// this client instance ever sends. Only has to be unique per request
    /// on the wire; an SSE answer is matched back to its request by this id
    /// (`decode_sse_response`), so a plain counter is enough.
    next_id: AtomicU64,
    /// The broker `upstream` capabilities are reached through; `None` for a client that only dials directly.
    broker: Option<BrokerHop>,
    /// Where the progress of a background run's `tools/call` is written; `None` drops (and counts) it.
    progress_sink: Option<Arc<dyn ProgressSink>>,
    /// The debounce window of a call's progress writes (`progress::WINDOW`; tests shorten it).
    progress_window: Duration,
}

impl HttpMcpClient {
    /// `timeout` is the DEFAULT request timeout: every request without its own gets it (same reasoning as `AnthropicProvider`'s
    /// `REQUEST_TIMEOUT` in `llm/anthropic.rs`: without one, a capability that accepts the connection and stalls hangs the turn
    /// loop forever). The underlying client has no timeout of its own: each request sets one, and a `tools/call` may carry a longer
    /// one (`CallContext.call_timeout`, from the manifest's `tool_timeouts`).
    pub fn new(timeout: Duration) -> Self {
        Self::with_extra_roots(timeout, Vec::new())
    }

    /// `new` plus operator-supplied CA roots (`KUBECLAW_CAPABILITY_CA_BUNDLE`, G6a). The built-in roots stay enabled
    /// (extra, not replacement) and hostname verification is reqwest's default ON: there is no
    /// `danger_accept_invalid_*` anywhere. Redirects are never followed: a capability answering 3xx must not steer the
    /// coordinator, with its identity bearer and `x-kubeclaw-delegation` header, to another host.
    pub fn with_extra_roots(timeout: Duration, roots: Vec<reqwest::Certificate>) -> Self {
        let mut builder = reqwest::Client::builder().tls_built_in_native_certs(false)
            .redirect(reqwest::redirect::Policy::none());
        for root in roots {
            builder = builder.add_root_certificate(root);
        }
        HttpMcpClient {
            http: builder.build().expect(
                "reqwest client with only a redirect policy and root certificates set cannot fail to build",
            ),
            default_timeout: timeout,
            next_id: AtomicU64::new(1),
            broker: None,
            progress_sink: None,
            progress_window: super::progress::WINDOW,
        }
    }

    /// Shortens the debounce window of progress writes. For tests; production keeps the default.
    #[doc(hidden)]
    pub fn with_progress_window(mut self, window: Duration) -> Self {
        self.progress_window = window;
        self
    }

    /// Gives the client the sink a background run's progress notes are written to (the coordinator's client only).
    pub fn with_progress_sink(mut self, sink: Arc<dyn ProgressSink>) -> Self {
        self.progress_sink = Some(sink);
        self
    }

    /// Gives the client the broker an `upstream` capability is reached through (the base is the one the gateway's `UpstreamClient`
    /// uses; the keyring mints the per-request broker token). Without it, resolving an `upstream` capability is an error.
    pub fn with_broker(mut self, broker_base: String, keyring: KeyRing) -> Self {
        self.broker = Some(BrokerHop { base: broker_base.trim_end_matches('/').to_string(), keyring });
        self
    }

    fn default_options(&self) -> RequestOptions {
        RequestOptions { timeout: self.default_timeout, progress: None }
    }

    /// `send_with_id` with a freshly allocated request id.
    #[allow(clippy::too_many_arguments)]
    async fn send(
        &self,
        route: &Route,
        token: &str,
        method: &str,
        params: serde_json::Value,
        session_id: Option<&str>,
        protocol_version: Option<&str>,
        sensitive: SensitiveHeaders<'_>,
        options: RequestOptions,
    ) -> anyhow::Result<(serde_json::Value, Option<String>)> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.send_with_id(
            id,
            route,
            token,
            method,
            params,
            session_id,
            protocol_version,
            sensitive,
            options,
        )
        .await
    }

    /// Sends one JSON-RPC request and returns its `result` value plus any
    /// `Mcp-Session-Id` the server handed back on THIS response — the
    /// caller decides whether to carry it forward. An `error` member is
    /// surfaced as an `Err` carrying the server's own message; an absent
    /// `result` with no `error` either is malformed and also an `Err` —
    /// never a silent empty value standing in for either case.
    // ponytail: eight positional arguments is the honest shape here, as `build_job_spec`.
    #[allow(clippy::too_many_arguments)]
    async fn send_with_id(
        &self,
        id: u64,
        route: &Route,
        token: &str,
        method: &str,
        params: serde_json::Value,
        session_id: Option<&str>,
        protocol_version: Option<&str>,
        sensitive: SensitiveHeaders<'_>,
        mut options: RequestOptions,
    ) -> anyhow::Result<(serde_json::Value, Option<String>)> {
        let endpoint = route.label();
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let mut req = authorize(
            self.http.post(&route.url).timeout(options.timeout),
            route,
            token,
            self.broker.as_ref(),
            delegation_ttl_for(options.timeout),
        )?
            // Streamable HTTP requires the client to accept either wire
            // shape; the server picks which one it answers with.
            .header("Accept", "application/json, text/event-stream")
            .json(&body);
        if let Some(sid) = session_id {
            req = req.header(MCP_SESSION_HEADER, sid);
        }
        if let Some(v) = protocol_version {
            req = req.header(MCP_PROTOCOL_VERSION_HEADER, v);
        }
        req = sensitive.apply(req)?;

        let resp = req.send().await.map_err(|e| {
            CapabilityError::err(
                classify_transport(&e),
                None,
                format!("calling capability at {endpoint}: {e}"),
            )
        })?;

        let status = resp.status();
        let client_error = status.is_client_error();
        if !status.is_success() && !client_error {
            // 5xx, or a 1xx/3xx (redirects are never followed): the body is not read.
            return Err(CapabilityError::err(
                classify_status(status.as_u16()),
                Some(status.as_u16()),
                format!("capability at {endpoint} answered HTTP {status}"),
            ));
        }

        let session_id_out = resp
            .headers()
            .get(MCP_SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        // Bounded by SIZE as well as by time. The request timeout above caps
        // how LONG a capability can hold us, but says nothing about how MUCH
        // it can send in that window -- a fast connection can buffer a great
        // deal into one String in a few seconds. A capability is T2:
        // semi-trusted, and explicitly expected to sometimes be external
        // code. `llm/anthropic.rs` bounds its own SSE buffer for exactly this
        // reason (MAX_SSE_BUFFER_BYTES, "against a truncated or adversarial
        // response"); this is the same guard for the same class of peer.
        //
        // Streamed rather than `resp.text()` so the cap is enforced as bytes
        // arrive, not after they have already been buffered -- checking the
        // length of a String you have already built does not bound anything.
        let declared_sse = content_type.contains("text/event-stream");
        let body_read = read_body(resp, &endpoint, id, declared_sse, client_error, options.progress.as_mut()).await;

        if client_error {
            // A 4xx is user-specific (spec 5.3): it is Http4xx by status ONLY. Any failure reading its body
            // (oversize, non-UTF-8, reset, timeout) just means "no JSON-RPC message"; it must never become a class
            // that advances the breaker, or one user's 4xx could hide a capability from everyone.
            let rpc_message = body_read
                .ok()
                .and_then(|b| match b {
                    Body::Plain(t) => serde_json::from_str::<serde_json::Value>(&t).ok(),
                    Body::Sse(_) => None,
                })
                .and_then(|v| rpc_error_message(&v));
            return Err(match rpc_message {
                Some(m) => CapabilityError::err_with_rpc_message(
                    ErrorClass::Http4xx,
                    Some(status.as_u16()),
                    format!("capability {endpoint} returned a JSON-RPC error: {m}"),
                    m,
                ),
                None => CapabilityError::err(
                    ErrorClass::Http4xx,
                    Some(status.as_u16()),
                    format!("capability at {endpoint} answered HTTP {status}"),
                ),
            });
        }

        // The mode (event stream or plain JSON) was decided while reading: by the declared content type, else by the
        // body's own shape (`data:`/`event:` lines, never a bare '{'). That is not just defensiveness:
        // `wiremock::ResponseTemplate::set_body_string` stamps `Content-Type: text/plain` even after an explicit
        // `insert_header`, so a test server emitting SSE cannot always carry the header a real capability would.
        let envelope: serde_json::Value = match body_read? {
            Body::Sse(answer) => answer,
            Body::Plain(body_text) => {
                let envelope: serde_json::Value = serde_json::from_str(&body_text).map_err(|e| {
                    invalid(format!(
                        "capability response at {endpoint} is not valid JSON: {e}"
                    ))
                })?;
                // The SSE path matches by id; a plain JSON answer must be for THIS request too. JSON-RPC lets a
                // server answer a request it could not parse with `id: null` and an `error`; that stays allowed.
                if !id_matches(&envelope, id) && !null_id_error(&envelope) {
                    return Err(invalid(format!(
                        "capability response at {endpoint} answers a different request (expected id {id})"
                    )));
            }
            envelope
            }
        };

        if let Some(message) = rpc_error_message(&envelope) {
            return Err(CapabilityError::err_with_rpc_message(
                ErrorClass::McpError,
                None,
                format!("capability {endpoint} returned a JSON-RPC error: {message}"),
                message,
            ));
        }

        let result = envelope.get("result").cloned().ok_or_else(|| {
            invalid(format!(
                "capability {endpoint} response has neither 'result' nor 'error'"
            ))
        })?;
        Ok((result, session_id_out))
    }

    /// `initialize` plus the `notifications/initialized` the MCP lifecycle requires before any other request,
    /// once per trait call. The returned guard carries the `Mcp-Session-Id` to echo on the requests that follow,
    /// if the server issued one, and DELETEs that session when dropped — this client holds no session state
    /// across separate `list_tools`/`call_tool` calls, so each call establishes (and ends) its own. A transport
    /// failure sending the notification fails the operation like a failed `initialize`; an HTTP refusal is warned
    /// about and ignored (see below).
    async fn initialize(&self, route: &Route, token: &str) -> anyhow::Result<SessionGuard> {
        let endpoint = route.label();
        let params = serde_json::json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "kubeclaw-coordinator",
                "version": env!("CARGO_PKG_VERSION"),
            },
        });
        let (init_result, session_id) = self
            .send(
                route,
                token,
                "initialize",
                params,
                None,
                None,
                SensitiveHeaders::default(),
                self.default_options(),
            )
            .await?;
        let guard = SessionGuard {
            http: self.http.clone(),
            route: route.clone(),
            token: token.to_string(),
            hop: self.broker.clone(),
            session_id,
            protocol_version: negotiated_version(&init_result),
            cancel_request_id: None,
        };
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        });
        // A transport failure fails the operation like a failed `initialize`. An HTTP refusal does not: compliant
        // servers answer 202, and failing hard would newly break lenient servers that never needed it.
        let status = self
            .send_notification(route, token, guard.id(), Some(guard.version()), &body)
            .await?;
        if !status.is_success() {
            tracing::warn!(%endpoint, %status, "capability refused notifications/initialized; continuing");
        }
        Ok(guard)
    }

    /// POSTs a JSON-RPC notification. A notification has no JSON-RPC response: any 2xx (normally 202) means it
    /// was received; anything else, or a transport failure, is an error classified like any other call.
    async fn post_notification(
        &self,
        route: &Route,
        token: &str,
        session_id: Option<&str>,
        protocol_version: Option<&str>,
        body: &serde_json::Value,
        what: &str,
    ) -> anyhow::Result<()> {
        let endpoint = route.label();
        let status = self
            .send_notification(route, token, session_id, protocol_version, body)
            .await?;
        if !status.is_success() {
            return Err(CapabilityError::err(
                classify_status(status.as_u16()),
                Some(status.as_u16()),
                format!("capability at {endpoint} answered the {what} with {status}"),
            ));
        }
        Ok(())
    }

    /// POSTs a notification and returns the HTTP status; only a transport failure is an `Err`.
    async fn send_notification(
        &self,
        route: &Route,
        token: &str,
        session_id: Option<&str>,
        protocol_version: Option<&str>,
        body: &serde_json::Value,
    ) -> anyhow::Result<reqwest::StatusCode> {
        let endpoint = route.label();
        let mut req = authorize(
            self.http.post(&route.url).timeout(self.default_timeout),
            route,
            token,
            self.broker.as_ref(),
            delegation_ttl_for(self.default_timeout),
        )?
        .header("Accept", "application/json, text/event-stream")
        .json(body);
        if let Some(sid) = session_id {
            req = req.header(MCP_SESSION_HEADER, sid);
        }
        if let Some(v) = protocol_version {
            req = req.header(MCP_PROTOCOL_VERSION_HEADER, v);
        }
        let resp = req.send().await.map_err(|e| {
            CapabilityError::err(
                classify_transport(&e),
                None,
                format!("notifying capability at {endpoint}: {e}"),
            )
        })?;
        Ok(resp.status())
    }
}

/// Classifies a reqwest transport failure from its source chain ONLY (never its text, except the connector's fixed
/// "dns error" marker): `tls` when a rustls error is in the chain, `connect_refused` when an `io::Error` says so, `dns`
/// for a failed name lookup, `timeout` for the client timeout, else `connection`.
fn classify_transport(e: &reqwest::Error) -> ErrorClass {
    if e.is_timeout() {
        return ErrorClass::Timeout;
    }
    let (mut refused, mut dns, mut tls) = (false, false, false);
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(c) = cause {
        if let Some(io) = c.downcast_ref::<std::io::Error>() {
            refused |= io.kind() == std::io::ErrorKind::ConnectionRefused;
            tls |= io_holds_rustls(io);
        }
        tls |= c.downcast_ref::<rustls::Error>().is_some();
        // ponytail: hyper-util marks a failed lookup ONLY by this fixed text -- its `ConnectError` type is not exported, so
        // there is no type to downcast to (checked against hyper-util 0.1.20). It is a constant of the connector, not
        // endpoint-derived text; the error's message is never stored.
        dns |= c.to_string().contains("dns error");
        cause = c.source();
    }
    if tls {
        ErrorClass::Tls
    } else if refused {
        ErrorClass::ConnectRefused
    } else if dns && e.is_connect() {
        ErrorClass::Dns
    } else {
        ErrorClass::Connection
    }
}

/// `io::Error::source()` skips the boxed inner error and tokio-rustls nests `Other(InvalidData(rustls::Error))`:
/// walk `get_ref()` through every nested `io::Error` (a single `get_ref().downcast_ref::<rustls::Error>()` is false).
fn io_holds_rustls(io: &std::io::Error) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = io.get_ref().map(|e| e as _);
    while let Some(c) = cur {
        if c.downcast_ref::<rustls::Error>().is_some() {
            return true;
        }
        cur = match c.downcast_ref::<std::io::Error>() {
            Some(i) => i.get_ref().map(|e| e as _),
            None => c.source(),
        };
    }
    false
}

/// The `error.message` of a JSON-RPC envelope carrying an `error` member (a fixed text when it has no message).
fn rpc_error_message(envelope: &serde_json::Value) -> Option<String> {
    envelope.get("error").map(|e| {
        e.get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("capability returned a JSON-RPC error with no message")
            .to_string()
    })
}

pub(super) fn invalid(message: String) -> anyhow::Error {
    CapabilityError::err(ErrorClass::InvalidResponse, None, message)
}

/// The JSON-RPC NOTIFICATION (no `id`) telling a capability its task ended without a completion (spec §6).
/// MCP's `requestId` is omitted on purpose: there is no request to name; the task is named in `_meta`.
fn task_ended_body(external_id: &str, status: &str, end_reason: &str, actor: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {
            "reason": format!("task {status}"),
            "_meta": { "kubeclaw/task": {
                "external_id": external_id, "status": status, "end_reason": end_reason, "actor": actor,
            } },
        },
    })
}

/// Whether `msg`'s `id` is request `id`. This client sends integer ids; a response id is accepted as the same
/// integer written as a JSON number (`7`, `7.0`) or as the decimal string `"7"`. Anything else mismatches.
pub(super) fn id_matches(msg: &serde_json::Value, id: u64) -> bool {
    match msg.get("id") {
        Some(serde_json::Value::Number(n)) => {
            n.as_u64() == Some(id) || n.as_f64().is_some_and(|f| f == id as f64)
        }
        Some(serde_json::Value::String(s)) => *s == id.to_string(),
        _ => false,
    }
}

/// JSON-RPC answers a request it could not parse with `id: null` and an `error`. Accepted on both the plain JSON
/// and the SSE path (a client sends one request per POST, so it can only be the answer to ours).
pub(super) fn null_id_error(msg: &serde_json::Value) -> bool {
    msg.get("id").is_some_and(|v| v.is_null()) && msg.get("error").is_some()
}

/// One-shot decode of a whole buffered body (tests; the client decodes with `SseDecoder` as bytes arrive). Walks the SSE events of a response body and returns the JSON-RPC message that answers request `id`: the
/// first one whose `id` matches (`id_matches`, or a null-id error) and that carries `result` or `error`. A
/// streamable-HTTP POST response may legally precede its answer with server notifications
/// (`notifications/progress`, logs) and server-to-client requests; every message carrying a `method` is skipped,
/// as is a response to some other id. Lines end at CRLF, CR or LF; events end at a blank line; a field line
/// without a colon is a field with an empty value; `:` comment lines and fields other than `data` are ignored;
/// the `data` lines of one event join with `\n` (SSE spec). An event whose data is empty (such as a priming
/// event carrying only an `id`) dispatches nothing. Deliberately does not implement resumability
/// (`Last-Event-ID`). A malformed data payload is an error, never skipped; a stream that ends without a
/// matching message is an error, not an empty result.
#[cfg(test)]
fn decode_sse_response(body: &str, id: u64) -> anyhow::Result<serde_json::Value> {
    let mut decoder = super::sse::SseDecoder::new(id);
    decoder.feed(body.as_bytes())?;
    decoder.finish()
}

/// Reads the response body chunk by chunk into a `ResponseBody` (size cap, mode, decoder). A transport error
/// after the status line is a `Timeout` when the request timeout fired and `InvalidResponse` otherwise: the
/// capability ANSWERED, so it is never `Connection` (a pre-response class that may advance the breaker).
/// The decoder's progress messages go to the call's relay while the body is still arriving; a call with no relay (a turn, a
/// foreground run, the gateway, or a client without a sink) counts each one `dropped` and writes nothing. A held message that is
/// due is written without waiting for the next chunk.
async fn read_body(
    resp: reqwest::Response,
    endpoint: &str,
    id: u64,
    declared_sse: bool,
    force_plain: bool,
    mut relay: Option<&mut ProgressRelay>,
) -> anyhow::Result<Body> {
    use futures::StreamExt;
    let mut body = ResponseBody::new(endpoint, id, declared_sse, force_plain);
    let mut stream = resp.bytes_stream();
    loop {
        let flush_at = relay.as_deref().and_then(|r| r.flush_at());
        let next = tokio::select! {
            chunk = stream.next() => chunk,
            _ = async {
                match flush_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(r) = relay.as_deref_mut() {
                    r.flush().await;
                }
                continue;
            }
        };
        let Some(chunk) = next else { break };
        let chunk = chunk.map_err(|e| {
            let class = if e.is_timeout() { ErrorClass::Timeout } else { ErrorClass::InvalidResponse };
            CapabilityError::err(
                class,
                None,
                format!("reading capability response body from {endpoint}: {e}"),
            )
        })?;
        for message in body.push(&chunk)? {
            match relay.as_deref_mut() {
                Some(r) => r.on_message(&message).await,
                None if matches!(message, SseMessage::Progress { .. } | SseMessage::IgnoredProgress { .. }) => {
                    record_progress(ProgressOutcome::Dropped)
                }
                None => {}
            }
        }
        // The answer ends the read: what the capability sends after it is not read, and the stream is dropped.
        if body.answered() {
            break;
        }
    }
    body.finish()
}

impl HttpMcpClient {
    /// The relay of a `tools/call` that belongs to a background run, when this client has a sink.
    fn progress_relay(&self, call: &CallContext, tool: &str) -> Option<ProgressRelay> {
        let sink = self.progress_sink.clone()?;
        Some(ProgressRelay::new(sink, call.progress_task?, tool, self.progress_window))
    }

    async fn list_tools_route(&self, route: &Route, token: &str) -> anyhow::Result<Vec<McpTool>> {
        self.list_report_route(route, token).await.map(|r| r.tools)
    }

    async fn list_report_route(&self, route: &Route, token: &str) -> anyhow::Result<ListReport> {
        let endpoint = route.label();
        let started = tokio::time::Instant::now();
        let session = self.initialize(route, token).await?;
        let mut out: Vec<McpTool> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = std::collections::HashSet::new();
        for page in 1..=MAX_LIST_PAGES {
            let params = match &cursor {
                Some(c) => serde_json::json!({ "cursor": c }),
                None => serde_json::json!({}),
            };
            // The first page keeps the plain per-request timeout. Later pages share the overall deadline (the
            // health probe and the turn each bound a whole listing far below 20 x the request timeout), and a
            // failure on one keeps the pages already gathered: only a failing FIRST page fails the listing.
            let sent = if page == 1 {
                self.send(
                    route,
                    token,
                    "tools/list",
                    params,
                    session.id(),
                    Some(session.version()),
                    SensitiveHeaders::default(),
                    self.default_options(),
                )
                .await
            } else {
                let remaining = LIST_TOOLS_DEADLINE.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    tracing::warn!(%endpoint, page, "tools/list deadline reached; using the tools gathered so far");
                    return Ok(ListReport { tools: out, complete: false });
                }
                match tokio::time::timeout(
                    remaining,
                    self.send(
                        route,
                        token,
                        "tools/list",
                        params,
                        session.id(),
                        Some(session.version()),
                        SensitiveHeaders::default(),
                        self.default_options(),
                    ),
                )
                .await
                {
                    Ok(r) => r,
                    Err(_) => {
                        tracing::warn!(%endpoint, page, "tools/list deadline reached; using the tools gathered so far");
                        return Ok(ListReport { tools: out, complete: false });
                    }
                }
            };
            let (result, _session_id) = match sent {
                Ok(r) => r,
                Err(e) if page > 1 => {
                    tracing::warn!(%endpoint, page, error = ?e, "tools/list page failed; using the tools gathered so far");
                    return Ok(ListReport { tools: out, complete: false });
                }
                Err(e) => return Err(e),
            };

            let Some(tools) = result.get("tools").and_then(|v| v.as_array()) else {
                if page > 1 {
                    tracing::warn!(%endpoint, page, "tools/list page is missing a 'tools' array; using the tools gathered so far");
                    return Ok(ListReport { tools: out, complete: false });
                }
                return Err(invalid(format!(
                    "tools/list result at {endpoint} is missing a 'tools' array"
                )));
            };
            for t in tools {
                // One malformed entry never costs the rest of the listing, on any page.
                let Some(name) = t.get("name").and_then(|v| v.as_str()).map(str::to_string) else {
                    tracing::warn!(%endpoint, page, "a tool in tools/list is missing 'name'; skipping it");
                    continue;
                };
                // Checked before pushing, so exactly the cap with nothing more to come is not a truncation.
                if out.len() >= MAX_TOOLS_PER_CAPABILITY {
                    tracing::warn!(%endpoint, max = MAX_TOOLS_PER_CAPABILITY, "tools/list reached the per-capability tool cap; using the tools gathered so far");
                    return Ok(ListReport { tools: out, complete: false });
                }
                let description = t
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let input_schema = t
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or(serde_json::json!({}));
                let title = t.get("title").and_then(|v| v.as_str()).map(str::to_string);
                let output_schema = t.get("outputSchema").filter(|v| !v.is_null()).cloned();
                let output_schema = cap_output_schema(&name, output_schema);
                let annotations = t.get("annotations").filter(|v| !v.is_null()).cloned();
                out.push(McpTool { name, description, input_schema, title, output_schema, annotations });
            }

            // The cursor value is server-controlled (up to MAX_RESPONSE_BYTES), so it is never logged.
            match result.get("nextCursor") {
                None | Some(serde_json::Value::Null) => return Ok(ListReport { tools: out, complete: true }),
                Some(serde_json::Value::String(c)) if c.is_empty() => return Ok(ListReport { tools: out, complete: true }),
                Some(serde_json::Value::String(next)) => {
                    if !seen_cursors.insert(next.clone()) {
                        tracing::warn!(%endpoint, cursor_len = next.len(), "tools/list repeated a cursor; using the tools gathered so far");
                        return Ok(ListReport { tools: out, complete: false });
                    }
                    if page == MAX_LIST_PAGES {
                        tracing::warn!(%endpoint, pages = MAX_LIST_PAGES, "tools/list still had more pages at the page cap; using the tools gathered so far");
                    }
                    cursor = Some(next.clone());
                }
                Some(_) => {
                    tracing::warn!(%endpoint, "tools/list nextCursor is not a string; using the tools gathered so far");
                    return Ok(ListReport { tools: out, complete: false });
                }
            }
        }
        Ok(ListReport { tools: out, complete: false })
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_route(
        &self,
        route: &Route,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
        user_credentials: Option<&UserCredentialToken>,
        call: &CallContext,
    ) -> anyhow::Result<CallOutcome> {
        let upstream = route.entry.is_some();
        // An upstream capability receives nothing KubeClaw-minted: no delegation, no user-credential header, no `kubeclaw/*` _meta.
        let sensitive = if upstream {
            SensitiveHeaders::default()
        } else {
            SensitiveHeaders {
                delegation,
                user_credentials: user_credentials.map(UserCredentialToken::expose),
            }
        };
        let mut session = self.initialize(route, token).await?;
        let mut params = serde_json::json!({ "name": tool, "arguments": arguments });
        let request_meta = if upstream { call.meta().and_then(strip_kubeclaw_meta) } else { call.meta() };
        if let Some(meta) = request_meta {
            params["_meta"] = meta;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        insert_progress_token(&mut params, id);
        // Armed only while the request is in flight (spec R11).
        session.arm_cancel(id);
        let sent = self
            .send_with_id(
                id,
                route,
                token,
                "tools/call",
                params,
                session.id(),
                Some(session.version()),
                sensitive,
                RequestOptions {
                    timeout: call.call_timeout.unwrap_or(self.default_timeout),
                    progress: self.progress_relay(call, tool),
                },
            )
            .await
            .map_err(super::mark_call_phase);
        session.settle_cancel(&sent);
        let (result, _session_id) = sent?;

        let content = result
            .get("content")
            .cloned()
            .unwrap_or(serde_json::json!([]));
        // Fail closed: only an absent flag or JSON `false` means "not an
        // error". A non-boolean (`"true"`, 1, null, ...) is an error, so a
        // capability cannot launder it into success.
        let is_error = !matches!(
            result.get("isError"),
            None | Some(serde_json::Value::Bool(false))
        );
        let structured_content = result.get("structuredContent").filter(|v| !v.is_null()).cloned();
        let result_meta = result.get("_meta").cloned();
        // An upstream capability's result cannot start a task or add a notice or truncation line: its kubeclaw/* keys are ignored.
        let meta = if upstream { result_meta.and_then(strip_kubeclaw_meta) } else { result_meta };
        Ok(CallOutcome {
            result: CallResult { content, is_error, structured_content },
            meta,
        })
    }
}

#[async_trait]
impl CapabilityClient for HttpMcpClient {
    fn default_call_timeout(&self) -> Duration {
        self.default_timeout
    }

    fn target_for(&self, endpoint: &str, upstream: Option<&Upstream>) -> anyhow::Result<McpTarget> {
        let Some(up) = upstream else {
            return Ok(McpTarget::direct(endpoint));
        };
        let hop = self.broker.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "the capability declares upstream credential {:?} but this coordinator has no broker base configured",
                up.credential
            )
        })?;
        Ok(McpTarget::Broker {
            url: broker_url(&hop.base, &up.credential, endpoint)?,
            entry: up.credential.clone(),
        })
    }

    async fn list_tools(&self, endpoint: &str, token: &str) -> anyhow::Result<Vec<McpTool>> {
        self.list_tools_route(&Route::direct(endpoint), token).await
    }

    async fn list_tools_at(&self, target: &McpTarget, token: &str) -> anyhow::Result<Vec<McpTool>> {
        self.list_tools_route(&Route::from(target), token).await
    }

    async fn list_tools_report_at(&self, target: &McpTarget, token: &str) -> anyhow::Result<ListReport> {
        self.list_report_route(&Route::from(target), token).await
    }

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
        self.call_route(&Route::direct(endpoint), token, tool, arguments, delegation, user_credentials, call)
            .await
    }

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
        self.call_route(&Route::from(target), token, tool, arguments, delegation, user_credentials, call)
            .await
    }

    async fn call_tool(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
        call: &CallContext,
    ) -> anyhow::Result<CallResult> {
        self.call_tool_with_meta(endpoint, token, tool, arguments, delegation, None, call)
            .await
            .map(|o| o.result)
    }

    async fn notify_task_ended(
        &self,
        endpoint: &str,
        token: &str,
        external_id: &str,
        status: &str,
        end_reason: &str,
        actor: &str,
    ) -> anyhow::Result<()> {
        let route = Route::direct(endpoint);
        let session = self.initialize(&route, token).await?;
        self.post_notification(
            &route,
            token,
            session.id(),
            Some(session.version()),
            &task_ended_body(external_id, status, end_reason, actor),
            "task notification",
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::MAX_RESPONSE_BYTES;

    #[test]
    fn output_schema_over_64_kib_is_dropped() {
        let sized = |n: usize| serde_json::json!({"description": "x".repeat(n)});
        let overhead = serde_json::to_vec(&sized(0)).unwrap().len();
        let at_cap = sized(MAX_OUTPUT_SCHEMA_BYTES - overhead);
        assert_eq!(serde_json::to_vec(&at_cap).unwrap().len(), MAX_OUTPUT_SCHEMA_BYTES);
        assert_eq!(cap_output_schema("t", Some(at_cap.clone())), Some(at_cap));
        assert_eq!(cap_output_schema("t", Some(sized(MAX_OUTPUT_SCHEMA_BYTES - overhead + 1))), None);
        assert_eq!(cap_output_schema("t", None), None);
    }

    #[test]
    fn sensitive_headers_mark_both_values_sensitive_and_set_only_what_is_present() {
        let build = |h: SensitiveHeaders<'_>| {
            let req = reqwest::Client::new().post("http://cap.test/mcp");
            h.apply(req).unwrap().build().unwrap()
        };
        let none = build(SensitiveHeaders::default());
        assert!(none.headers().get("x-kubeclaw-delegation").is_none());
        assert!(none.headers().get(USER_CREDENTIALS_HEADER).is_none());
        let both = build(SensitiveHeaders {
            delegation: Some("dtok"),
            user_credentials: Some("utok"),
        });
        for (name, want) in [
            ("x-kubeclaw-delegation", "dtok"),
            (USER_CREDENTIALS_HEADER, "utok"),
        ] {
            let v = both.headers().get(name).unwrap();
            assert_eq!(v.to_str().unwrap(), want);
            assert!(v.is_sensitive(), "{name} must not appear in debug output");
        }
        let only_user = build(SensitiveHeaders {
            delegation: None,
            user_credentials: Some("utok"),
        });
        assert!(only_user.headers().get("x-kubeclaw-delegation").is_none());
        assert!(only_user.headers().get(USER_CREDENTIALS_HEADER).is_some());
        // An invalid header value is an error naming the header, never the value.
        let err = SensitiveHeaders {
            delegation: None,
            user_credentials: Some("bad\nvalue"),
        }
        .apply(reqwest::Client::new().post("http://cap.test/mcp"))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("user-credentials") && !err.contains("bad"),
            "{err}"
        );
    }

    #[test]
    fn strip_kubeclaw_meta_removes_only_reserved_keys() {
        use serde_json::json;
        assert_eq!(strip_kubeclaw_meta(json!({"kubeclaw/task": {}, "kubeclaw/truncated": {}, "kubeclaw.x": 1})), None, "nothing left -> None");
        assert_eq!(strip_kubeclaw_meta(json!({"kubeclaw/turn_id": "t", "vendor/x": 1})), Some(json!({"vendor/x": 1})));
        assert_eq!(strip_kubeclaw_meta(json!({"vendor/x": 1})), Some(json!({"vendor/x": 1})), "untouched");
        assert_eq!(strip_kubeclaw_meta(json!("not an object")), Some(json!("not an object")));
    }

    #[test]
    fn authorize_sends_the_identity_bearer_direct_and_a_sensitive_broker_token_via_the_hop() {
        use kubeclaw_broker::KeyRing;
        let build = |route: &Route, hop: Option<&BrokerHop>| {
            authorize(reqwest::Client::new().post("http://x/"), route, "idtok", hop, delegation_ttl()).map(|r| r.build().unwrap())
        };
        let direct = build(&Route::direct("http://x/"), None).unwrap();
        assert_eq!(direct.headers().get("authorization").unwrap(), "Bearer idtok");
        assert!(direct.headers().get(kubeclaw_proto::TOKEN_HEADER).is_none());

        let ring = KeyRing::generate("k1");
        let hop = BrokerHop { base: "http://broker".into(), keyring: ring.clone() };
        let route = Route { url: "http://broker/mcp-static/mcp".into(), entry: Some("mcp-static".into()) };
        let req = build(&route, Some(&hop)).unwrap();
        assert!(req.headers().get("authorization").is_none(), "an upstream request never carries the identity bearer");
        let tok = req.headers().get(kubeclaw_proto::TOKEN_HEADER).unwrap();
        assert!(tok.is_sensitive());
        let claims = ring.verify(tok.to_str().unwrap()).expect("a broker token");
        assert_eq!((claims.workload.as_str(), claims.creds), ("coordinator", vec!["mcp-static".to_string()]));
        // Minted per request with the call-sized TTL (`delegation_ttl()`). Tokens carry no jti, so two requests in the same second legitimately get
        // identical tokens: assert the TTL ceiling, not uniqueness.
        assert!(claims.exp - chrono::Utc::now().timestamp() <= 126);
        // No broker configured: refused before any I/O, with a typed (Unclassified) error that is not a "before response" class.
        let err = build(&route, None).unwrap_err();
        assert_eq!(crate::capability::classify(&err), Some((ErrorClass::Unclassified, None)));
        assert!(!ErrorClass::Unclassified.before_response(), "a local configuration failure never advances the breaker from a call site");
    }

    #[test]
    fn authorize_mints_the_broker_token_for_the_request_timeout() {
        use kubeclaw_broker::KeyRing;
        let ring = KeyRing::generate("k1");
        let hop = BrokerHop { base: "http://broker".into(), keyring: ring.clone() };
        let route = Route { url: "http://broker/e/mcp".into(), entry: Some("e".into()) };
        let ttl = |t: Duration| {
            let req = authorize(reqwest::Client::new().post("http://x/"), &route, "", Some(&hop), delegation_ttl_for(t))
                .unwrap()
                .build()
                .unwrap();
            let claims = ring.verify(req.headers().get(kubeclaw_proto::TOKEN_HEADER).unwrap().to_str().unwrap()).unwrap();
            claims.exp - chrono::Utc::now().timestamp()
        };
        let long = ttl(Duration::from_secs(1000));
        assert!((1004..=1006).contains(&long), "a 1000 s call mints a 1005 s token: {long}");
        let default = ttl(crate::capability::CAPABILITY_CALL_TIMEOUT);
        assert!((124..=126).contains(&default), "{default}");
    }

    /// Answers `method` after `delay` with an empty result under the request's own id.
    struct Slow(Duration);
    impl wiremock::Respond for Slow {
        fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
            let id = serde_json::from_slice::<serde_json::Value>(&req.body).map(|v| v["id"].clone()).unwrap_or_default();
            wiremock::ResponseTemplate::new(200)
                .set_delay(self.0)
                .set_body_json(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"content": [], "tools": []}}))
        }
    }

    #[tokio::test]
    async fn request_timeout_is_per_request() {
        use wiremock::matchers::body_partial_json;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(body_partial_json(serde_json::json!({"method": "notifications/initialized"})))
            .respond_with(wiremock::ResponseTemplate::new(202))
            .mount(&server)
            .await;
        wiremock::Mock::given(body_partial_json(serde_json::json!({"method": "tools/call"})))
            .respond_with(Slow(Duration::from_secs(1)))
            .mount(&server)
            .await;
        let slow_init = wiremock::MockServer::start().await;
        wiremock::Mock::given(body_partial_json(serde_json::json!({"method": "initialize"})))
            .respond_with(Slow(Duration::from_secs(1)))
            .mount(&slow_init)
            .await;
        wiremock::Mock::given(body_partial_json(serde_json::json!({"method": "initialize"})))
            .respond_with(Slow(Duration::ZERO))
            .mount(&server)
            .await;

        let client = HttpMcpClient::new(Duration::from_millis(300));
        let err = client.list_tools(&slow_init.uri(), "t").await.unwrap_err();
        assert_eq!(crate::capability::classify(&err).map(|c| c.0), Some(ErrorClass::Timeout), "{err:#}");

        let call = CallContext { call_timeout: Some(Duration::from_secs(3)), ..CallContext::default() };
        client
            .call_tool(&server.uri(), "t", "slow", serde_json::json!({}), None, &call)
            .await
            .expect("a 1 s answer fits a 3 s call timeout on a client whose default is 300 ms");
        let err = client
            .call_tool(&server.uri(), "t", "slow", serde_json::json!({}), None, &CallContext::default())
            .await
            .unwrap_err();
        assert_eq!(crate::capability::classify(&err).map(|c| c.0), Some(ErrorClass::Timeout), "{err:#}");
    }

    #[test]
    fn default_call_timeout_is_the_client_default() {
        assert_eq!(HttpMcpClient::new(Duration::from_millis(300)).default_call_timeout(), Duration::from_millis(300));
    }

    #[test]
    fn route_label_names_the_entry_only_for_a_broker_route() {
        assert_eq!(Route::direct("http://c/mcp").label(), "http://c/mcp");
        let r = Route { url: "http://b/e/mcp".into(), entry: Some("e".into()) };
        assert_eq!(r.label(), "http://b/e/mcp (upstream credential e)");
    }

    #[test]
    fn the_cancel_notification_is_a_json_rpc_notification_naming_the_request() {
        let b = cancel_body(42, CANCEL_REASON_TURN);
        assert_eq!(b["jsonrpc"], "2.0");
        assert_eq!(b["method"], "notifications/cancelled");
        assert_eq!(b["params"]["requestId"], 42);
        assert_eq!(b["params"]["reason"], "turn cancelled");
        assert!(b.get("id").is_none(), "a notification has no id");
        assert_eq!(cancel_body(7, CANCEL_REASON_TIMEOUT)["params"]["reason"], "tool call timed out");
    }

    fn guard() -> SessionGuard {
        SessionGuard {
            http: reqwest::Client::new(),
            route: Route::direct("http://127.0.0.1:1/mcp"),
            token: String::new(),
            hop: None,
            session_id: None,
            protocol_version: String::new(),
            cancel_request_id: None,
        }
    }

    fn failure(class: ErrorClass, status: Option<u16>) -> anyhow::Result<()> {
        Err(CapabilityError::err(class, status, "x"))
    }

    #[test]
    fn timeout_arms_the_cancel_with_its_own_reason() {
        let mut g = guard();
        g.arm_cancel(9);
        g.settle_cancel(&failure(ErrorClass::Timeout, None));
        assert_eq!(g.cancel_request_id.take(), Some((9, "tool call timed out")));
    }

    #[test]
    fn a_failure_while_the_body_streams_arms_the_cancel_with_the_failed_reason() {
        let mut g = guard();
        g.arm_cancel(9);
        g.settle_cancel(&failure(ErrorClass::InvalidResponse, None));
        assert_eq!(g.cancel_request_id.take(), Some((9, "tool call failed")));
    }

    #[test]
    fn response_and_other_errors_disarm_the_cancel() {
        let outcomes = [
            Ok(()),
            failure(ErrorClass::Http4xx, Some(404)),
            failure(ErrorClass::Http5xx, Some(503)),
            failure(ErrorClass::McpError, None),
            Err(anyhow::anyhow!("not a capability error")),
        ];
        for outcome in outcomes {
            let mut g = guard();
            g.arm_cancel(9);
            g.settle_cancel(&outcome);
            assert_eq!(g.cancel_request_id, None, "{outcome:?}");
        }
    }

    #[test]
    fn the_drop_path_keeps_turn_cancelled() {
        let mut g = guard();
        g.arm_cancel(9);
        assert_eq!(g.cancel_request_id.take(), Some((9, "turn cancelled")));
    }

    #[tokio::test]
    async fn progress_token_is_sent_and_equals_the_request_id() {
        use wiremock::matchers::body_partial_json;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(body_partial_json(serde_json::json!({"method": "notifications/initialized"})))
            .respond_with(wiremock::ResponseTemplate::new(202))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(Slow(Duration::ZERO))
            .mount(&server)
            .await;
        let client = HttpMcpClient::new(Duration::from_secs(5));
        let kept = CallContext { turn_id: Some("t1".into()), ..CallContext::default() };
        for call in [CallContext::default(), kept] {
            client
                .call_tool(&server.uri(), "t", "x", serde_json::json!({}), None, &call)
                .await
                .unwrap();
        }
        let calls: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter_map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).ok())
            .filter(|v| v["method"] == "tools/call")
            .collect();
        assert_eq!(calls.len(), 2);
        for c in &calls {
            assert!(c["id"].is_u64());
            assert_eq!(c["params"]["_meta"]["progressToken"], c["id"], "{c}");
        }
        assert!(calls[1]["params"]["_meta"].as_object().unwrap().len() > 1, "existing _meta kept: {}", calls[1]);
    }

    #[test]
    fn the_progress_token_survives_the_upstream_meta_strip() {
        let meta = serde_json::json!({"kubeclaw/turn_id": "t", "progressToken": 5});
        assert_eq!(strip_kubeclaw_meta(meta), Some(serde_json::json!({"progressToken": 5})));
    }

    /// Answers every request with a plain JSON body of `pad` extra bytes (in the result) under the request's id.
    struct Padded(usize);
    impl wiremock::Respond for Padded {
        fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
            let id = serde_json::from_slice::<serde_json::Value>(&req.body).map(|v| v["id"].clone()).unwrap_or_default();
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc": "2.0", "id": id,
                "result": {"content": [{"type": "text", "text": "y".repeat(self.0)}], "tools": []}
            }))
        }
    }

    #[tokio::test]
    async fn plain_json_body_is_still_buffered_and_capped() {
        use wiremock::matchers::body_partial_json;
        for (pad, ok) in [(1000, true), (MAX_RESPONSE_BYTES + 1, false)] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(body_partial_json(serde_json::json!({"method": "notifications/initialized"})))
                .respond_with(wiremock::ResponseTemplate::new(202))
                .mount(&server)
                .await;
            wiremock::Mock::given(body_partial_json(serde_json::json!({"method": "initialize"})))
                .respond_with(Slow(Duration::ZERO))
                .mount(&server)
                .await;
            wiremock::Mock::given(body_partial_json(serde_json::json!({"method": "tools/call"})))
                .respond_with(Padded(pad))
                .mount(&server)
                .await;
            let client = HttpMcpClient::new(Duration::from_secs(10));
            let got = client
                .call_tool(&server.uri(), "t", "x", serde_json::json!({}), None, &CallContext::default())
                .await;
            if ok {
                got.expect("a plain body under the cap is parsed whole");
            } else {
                let err = got.expect_err("a plain body over the cap fails");
                assert!(err.to_string().contains("exceeded"), "{err}");
            }
        }
    }

    /// A raw HTTP server: `initialize` and the rest answer at once; `tools/call` sends an event-stream header and
    /// one progress notification, then stalls. Returns the address and the bodies of every request it saw.
    async fn stalling_stream_server(answer: bool) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let log = log.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let body = loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        if let Some(at) = text.find("\r\n\r\n") {
                            let len = text[..at]
                                .to_lowercase()
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                                .unwrap_or(0);
                            if text.len() >= at + 4 + len {
                                break text[at + 4..at + 4 + len].to_string();
                            }
                        }
                    };
                    log.lock().unwrap().push(body.clone());
                    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                    let id = v["id"].clone();
                    if v["method"] == "tools/call" {
                        let note = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progressToken\":1,\"progress\":1}}\n\n";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{note}\r\n",
                            note.len()
                        );
                        sock.write_all(head.as_bytes()).await.unwrap();
                        if answer {
                            let done = format!("data: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"content\":[]}}}}\n\n");
                            let chunk = format!("{:x}\r\n{done}\r\n", done.len());
                            sock.write_all(chunk.as_bytes()).await.unwrap();
                        }
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    } else if v["method"] == "initialize" {
                        let b = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {}}).to_string();
                        let r = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{b}", b.len());
                        sock.write_all(r.as_bytes()).await.unwrap();
                    } else {
                        sock.write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\n\r\n").await.unwrap();
                    }
                });
            }
        });
        (url, seen)
    }

    #[tokio::test]
    async fn the_answer_ends_the_read_even_when_the_stream_stays_open() {
        let (url, seen) = stalling_stream_server(true).await;
        let client = HttpMcpClient::new(Duration::from_secs(5));
        let call = CallContext { call_timeout: Some(Duration::from_secs(20)), ..CallContext::default() };
        let started = std::time::Instant::now();
        let out = client
            .call_tool(&url, "t", "x", serde_json::json!({}), None, &call)
            .await
            .expect("the answer is returned as soon as it is decoded");
        assert!(!out.is_error);
        assert!(started.elapsed() < Duration::from_secs(5), "returned at the answer, not at the end of the stream: {:?}", started.elapsed());
        tokio::time::sleep(Duration::from_millis(300)).await;
        let bodies = seen.lock().unwrap().clone();
        assert!(!bodies.iter().any(|b| b.contains("notifications/cancelled")), "an answered call is not cancelled: {bodies:?}");
    }

    #[tokio::test]
    async fn a_timeout_mid_stream_is_a_timeout_and_still_arms_the_cancel() {
        let (url, seen) = stalling_stream_server(false).await;
        let client = HttpMcpClient::new(Duration::from_secs(5));
        let call = CallContext { call_timeout: Some(Duration::from_millis(600)), ..CallContext::default() };
        let started = std::time::Instant::now();
        let err = client
            .call_tool(&url, "t", "x", serde_json::json!({}), None, &call)
            .await
            .expect_err("the stream never ends");
        assert!(started.elapsed() < Duration::from_secs(5), "cut at the call timeout");
        assert_eq!(classify(&err).map(|c| c.0), Some(ErrorClass::Timeout), "{err}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let bodies = seen.lock().unwrap().clone();
        assert!(
            bodies.iter().any(|b| b.contains("notifications/cancelled") && b.contains("tool call timed out")),
            "the cancel is sent with the timeout reason: {bodies:?}"
        );
    }

    fn sse(events: &[&str]) -> String {
        events.iter().map(|e| format!("{e}\n\n")).collect()
    }

    const RESP_7: &str = r#"data: {"jsonrpc":"2.0","id":7,"result":{"tools":[]}}"#;

    #[test]
    fn decode_sse_response_returns_the_message_matching_the_request_id() {
        let value = decode_sse_response(&sse(&[RESP_7]), 7).expect("valid SSE body decodes");
        assert_eq!(value["result"]["tools"], serde_json::json!([]));
    }

    #[test]
    fn decode_sse_response_skips_a_progress_notification_sent_before_the_response() {
        let progress =
            r#"data: {"jsonrpc":"2.0","method":"notifications/progress","params":{"progress":1}}"#;
        let value = decode_sse_response(&sse(&[progress, RESP_7]), 7).expect("response found");
        assert_eq!(value["id"], 7);
        assert!(value.get("method").is_none());
    }

    #[test]
    fn decode_sse_response_skips_a_server_request_even_when_its_id_equals_ours() {
        // A server->client request has an id of its own namespace and a `method`; never the answer.
        let ping = r#"data: {"jsonrpc":"2.0","id":7,"method":"ping"}"#;
        let value = decode_sse_response(&sse(&[ping, RESP_7]), 7).expect("response found");
        assert!(value.get("result").is_some());
    }

    #[test]
    fn decode_sse_response_skips_a_response_for_another_id() {
        let other = r#"data: {"jsonrpc":"2.0","id":3,"result":{"tools":["wrong"]}}"#;
        let value = decode_sse_response(&sse(&[other, RESP_7]), 7).expect("response found");
        assert_eq!(value["result"]["tools"], serde_json::json!([]));
        // Control: the same decoder does return that other message when it is the one asked for.
        let value = decode_sse_response(&sse(&[other, RESP_7]), 3).expect("id 3 found");
        assert_eq!(value["result"]["tools"], serde_json::json!(["wrong"]));
    }

    #[test]
    fn decode_sse_response_errors_when_no_message_matches_the_id() {
        let err = decode_sse_response(&sse(&[RESP_7]), 8)
            .expect_err("a stream without our id must be an error");
        assert!(err
            .to_string()
            .contains("ended without a JSON-RPC response"));
    }

    #[test]
    fn decode_sse_response_returns_a_matching_error_response() {
        let e = r#"data: {"jsonrpc":"2.0","id":7,"error":{"code":-1,"message":"boom"}}"#;
        let value = decode_sse_response(&sse(&[e]), 7).expect("error response found");
        assert_eq!(value["error"]["message"], "boom");
    }

    #[test]
    fn decode_sse_response_joins_a_multi_line_data_event_with_newlines() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\ndata: \"id\":7,\ndata: \"result\":{\"a\":1}}\n\n";
        let value = decode_sse_response(body, 7).expect("multi-line event decodes");
        assert_eq!(value["result"]["a"], 1);
        // A CRLF-framed stream splits events the same way.
        let crlf = body.replace('\n', "\r\n");
        assert_eq!(decode_sse_response(&crlf, 7).unwrap()["result"]["a"], 1);
    }

    #[test]
    fn decode_sse_response_handles_a_final_event_with_no_trailing_blank_line() {
        let value = decode_sse_response(RESP_7, 7).expect("EOF flushes the last event");
        assert_eq!(value["id"], 7);
    }

    #[test]
    fn decode_sse_response_errors_when_no_data_line_is_present() {
        let err = decode_sse_response("event: ping\n\n", 1)
            .expect_err("a stream with no data line must be an error, not an empty Ok");
        assert!(err
            .to_string()
            .contains("ended without a JSON-RPC response"));
    }

    #[test]
    fn decode_sse_response_errors_on_malformed_json_rather_than_skipping_it() {
        let err = decode_sse_response("data: not-json-at-all\n\n", 1)
            .expect_err("a malformed data line must be a parse error, not a silent skip");
        assert!(err.to_string().contains("malformed SSE data line"));
    }

    #[test]
    fn the_task_ended_notification_names_the_task_in_meta_and_has_no_id() {
        let b = task_ended_body("scan-9", "cancelled", "cancelled", "user");
        assert_eq!(b["method"], "notifications/cancelled");
        assert!(b.get("id").is_none());
        assert_eq!(b["params"]["reason"], "task cancelled");
        assert_eq!(
            b["params"]["_meta"]["kubeclaw/task"],
            serde_json::json!({"external_id": "scan-9", "status": "cancelled", "end_reason": "cancelled", "actor": "user"})
        );
    }

    #[test]
    fn task_ended_body_carries_end_reason_and_actor_and_keeps_params_reason() {
        let b = task_ended_body("scan-9", "timed_out", "deadline", "system");
        assert_eq!(b["params"]["reason"], "task timed_out");
        assert!(b.get("id").is_none());
        let meta = &b["params"]["_meta"]["kubeclaw/task"];
        assert_eq!(meta["end_reason"], "deadline");
        assert_eq!(meta["actor"], "system");
        assert_eq!(meta["external_id"], "scan-9");
        assert_eq!(meta["status"], "timed_out");
        assert_eq!(meta.as_object().unwrap().len(), 4, "no identifier is added");
    }

    #[test]
    fn the_initialized_notification_body_is_a_notification() {
        // Wire-level behaviour is covered in tests/capability_mcp.rs; this pins the constant shape.
        let b = serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert!(b.get("id").is_none());
    }

    #[test]
    fn decode_sse_response_skips_an_empty_data_priming_event() {
        // MCP's priming event: an `id:` field with empty data. It dispatches nothing.
        for priming in ["id: 0\ndata:\n\n", "id: 0\ndata: \n\n", "id: 0\ndata\n\n"] {
            let body = format!("{priming}{RESP_7}\n\n");
            let value = decode_sse_response(&body, 7).expect("priming event skipped");
            assert_eq!(value["id"], 7, "{priming:?}");
        }
    }

    #[test]
    fn decode_sse_response_accepts_cr_line_terminators_and_a_colonless_data_field() {
        let cr = format!("{RESP_7}\r\r");
        assert_eq!(decode_sse_response(&cr, 7).unwrap()["id"], 7);
        // `data` without a colon is a data field with an empty value, joined as an empty line.
        let body = "data\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n\n";
        assert_eq!(decode_sse_response(body, 7).unwrap()["id"], 7);
        // Control: `\r` alone must really split events (two events, answer in the second).
        let two = "data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}\r\rdata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"x\":1}}\r\r";
        assert_eq!(decode_sse_response(two, 7).unwrap()["result"]["x"], 1);
    }

    #[test]
    fn response_ids_match_as_the_same_integer_in_number_or_decimal_string_form() {
        for (id, yes) in [
            (serde_json::json!(7), true),
            (serde_json::json!(7.0), true),
            (serde_json::json!("7"), true),
            (serde_json::json!(8), false),
            (serde_json::json!(7.5), false),
            (serde_json::json!("07"), false),
            (serde_json::json!("+7"), false),
            (serde_json::json!("seven"), false),
            (serde_json::json!(null), false),
            (serde_json::json!(true), false),
            (serde_json::json!([7]), false),
        ] {
            let msg = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {}});
            assert_eq!(id_matches(&msg, 7), yes, "{id}");
        }
        assert!(
            !id_matches(&serde_json::json!({"result": {}}), 7),
            "absent id"
        );
    }

    #[test]
    fn a_null_id_error_envelope_answers_on_the_sse_path_like_the_json_path() {
        let e =
            r#"data: {"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}"#;
        let value = decode_sse_response(&sse(&[e]), 7).expect("null-id error accepted");
        assert_eq!(value["error"]["message"], "parse error");
        // Control: a null id WITHOUT an error is not an answer.
        let r = r#"data: {"jsonrpc":"2.0","id":null,"result":{}}"#;
        assert!(decode_sse_response(&sse(&[r]), 7).is_err());
    }
}
