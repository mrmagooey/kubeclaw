//! `POST /mcp` (docs/specs/2026-10-02-v2-capability-composition.md §4.9, §13 C11): a
//! stateless streamable-HTTP MCP server on the gateway listener (no session ids issued
//! or read). `tools/list` shows the intersection (live `uses` ∩ registered ∩
//! `authorize`); `tools/call` invokes the callee through the existing `CapabilityClient`
//! with a FRESH identity token and, iff the callee declares `uses`, a CHILD delegation
//! at depth + 1 whose lifetime is exactly the parent's remaining lifetime.
use super::error::Reason;
use super::permits::Pool;
use super::wire::{has_duplicate_key_in_request_or_params, read_capped_body};
use super::nested_approval;
use super::{
    admit_session, admit_target, authenticate, extract_token, refuse, run_of, task_id_of, GatewayState,
    Target,
};
use crate::capability::health::Source;
use super::listing::{resolve_listed_tool, ListedTool, ResolveFailure};
use crate::capability::structured;
use crate::capability::{delegation_ttl, mcp::MCP_PROTOCOL_VERSION, CallContext, ErrorClass, McpTarget, McpTool};
use crate::principal_claims::{
    mint_workload_identity, ClaimsContext, ClaimsMintError, WorkloadIdentityRequest,
};
use crate::activity::event::{EventBody, RefusedBy, ToolFinishedDetail, ToolStartedDetail};
use crate::quota::QuotaKind;
use crate::turn::hooks::{self, GuardEnv, GuardSubject, ToolCallVerdict};
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use kubeclaw_store::capability::CapabilityRow;
use kubeclaw_store::registry::IdentityClaimsDecl;
use kubeclaw_store::{registry, PrincipalId};
use serde_json::{json, Value};
use futures::StreamExt;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Every declared capability `Y` for which `name` is `<Y>__<raw>` (raw non-empty),
/// with the remainder passed to the callee VERBATIM.
fn prefix_matches<'a>(name: &'a str, capabilities: &'a [String]) -> Vec<(&'a str, &'a str)> {
    capabilities
        .iter()
        .filter_map(|y| {
            name.strip_prefix(y.as_str())
                .and_then(|r| r.strip_prefix("__"))
                .map(|raw| (y.as_str(), raw))
        })
        .filter(|(_, raw)| !raw.is_empty())
        .collect()
}

/// Longest-prefix resolution of a qualified `<Y>__<tool>` name over the live
/// `uses.capabilities` (used when the match is unique; see `tools_call`, which
/// refuses an ambiguous name outright).
#[cfg(test)]
pub(crate) fn resolve_tool_name<'a>(
    name: &'a str,
    capabilities: &'a [String],
) -> Option<(&'a str, &'a str)> {
    prefix_matches(name, capabilities)
        .into_iter()
        .max_by_key(|(y, _)| y.len())
}

/// Candidate capability names a qualified name could be addressed to: every prefix
/// before a `__` separator (bounded, so a hostile name cannot fan out the query).
fn undeclared_candidates(name: &str) -> Vec<String> {
    name.match_indices("__")
        .map(|(i, _)| i)
        .filter(|&i| i > 0 && i + 2 < name.len())
        .take(64)
        .map(|i| name[..i].to_string())
        .collect()
}

/// `exp` of an ALREADY-VERIFIED delegation token (§4.1's `DelegationClaims` carries none).
pub(super) fn token_exp(token: &str) -> Option<i64> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let payload = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
    serde_json::from_slice::<Value>(&payload).ok()?["exp"].as_i64()
}

/// The child delegation for a callee that declares `uses` (spec §13 C11): same
/// sub/mode/turn context, `via` = the callee, `depth` = parent + 1, and a lifetime
/// that ends EXACTLY when the parent's does (the TTL keeps sub-second precision so
/// the token's whole-second `exp` equals the parent's, never later).
fn mint_child(
    state: &GatewayState,
    claims: &DelegationClaims,
    callee: &str,
    child_depth: u8,
    parent_token: &str,
    guard_hops: Option<u8>,
) -> anyhow::Result<String> {
    let exp = token_exp(parent_token)
        .and_then(|e| u64::try_from(e).ok())
        .ok_or_else(|| anyhow::anyhow!("parent token has no usable exp"))?;
    let ttl = (UNIX_EPOCH + Duration::from_secs(exp))
        .duration_since(SystemTime::now())
        .map_err(|_| anyhow::anyhow!("parent token has already expired"))?;
    state.keyring.mint_delegation(
        // A nested call stays in its parent's budgeted tree.
        &DelegationClaims { tree: claims.tree.clone(), cid: claims.cid.clone(),
            agent_run: claims.agent_run.clone(),
            guard_hops,
            sub: claims.sub.clone(),
            via: format!("capability:{callee}"),
            mode: claims.mode,
            turn_id: claims.turn_id.clone(),
            channel_instance: claims.channel_instance.clone(),
            conversation_ref: claims.conversation_ref.clone(),
            depth: child_depth,
            epoch: claims.epoch,
            task_id: claims.task_id.clone(),
            // A nested call stays in its parent's scope.
            scope: claims.scope.clone(),
        },
        ttl,
    )
}

fn jsonrpc_result(id: Value, result: Value) -> Response {
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}
/// A JSON-RPC error answer (HTTP 200). Its metrics outcome is `method_not_found` for -32601 and `invalid_request` otherwise, never `ok`.
fn jsonrpc_error(id: Value, code: i64, message: &str) -> Response {
    let mut resp = Json(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})).into_response();
    let outcome = if code == -32601 { "method_not_found" } else { "invalid_request" };
    resp.extensions_mut().insert(super::metrics::GatewayOutcome(outcome));
    resp
}
/// An `isError` result with a fixed text. Failures carry only a fixed string; the one deliberate exception is a guard refusal
/// (`tool call refused by <guard>[: <user_message>]`), whose guard name and sanitised `user_message` reach the calling capability,
/// as the model sees them on the turn path.
pub(super) fn is_error_result(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

struct RpcRequest {
    id: Value,
    method: String,
    params: Value,
}

/// §4.7 step 3a for `/mcp`: a single JSON-RPC object with a string `method`.
fn parse_request(body: &[u8]) -> Result<RpcRequest, Reason> {
    // Parser differential: a repeated `params`/`name` key must not decide differently here and there.
    if has_duplicate_key_in_request_or_params(body) {
        return Err(Reason::InvalidRequest(
            "invalid_request_error: duplicate keys in the request body",
        ));
    }
    let v: Value = serde_json::from_slice(body)
        .map_err(|_| Reason::InvalidRequest("invalid_request_error: body is not valid JSON"))?;
    let obj = v.as_object().ok_or(Reason::InvalidRequest(
        "invalid_request_error: body must be a single JSON-RPC object",
    ))?;
    let method = obj
        .get("method")
        .and_then(|m| m.as_str())
        .ok_or(Reason::InvalidRequest(
            "invalid_request_error: method must be a string",
        ))?;
    Ok(RpcRequest {
        id: obj.get("id").cloned().unwrap_or(Value::Null),
        method: method.to_string(),
        params: obj.get("params").cloned().unwrap_or_else(|| json!({})),
    })
}

pub(crate) async fn handler(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match run(&state, headers, body).await {
        Ok(resp) => resp,
        Err(reason) => reason.into_response(),
    }
}

async fn run(
    state: &Arc<GatewayState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Reason> {
    let pre_auth = state.take_pre_auth()?;
    let bytes = read_capped_body(state, &headers, body).await?;
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway /mcp request refused before a verified principal"
        );
    })?;
    // `take_route` moves a depth-2+ call to the nested pool. The permit lives to the end of this function (the whole request).
    let _permit = state.take_route(Pool::Mcp, &claims)?;
    drop(pre_auth);
    let req = parse_request(&bytes)?;
    // The flag is raised BEFORE the timed-out handler future is dropped, so a `CallMetric` dropped mid-call can tell the deadline
    // (`gateway_timeout`) from a plain drop such as a client disconnect (`client_closed`).
    let deadline_hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stretch = Arc::new(Stretch::default());
    let work = DEADLINE_HIT.scope(deadline_hit.clone(), DEADLINE_STRETCH.scope(stretch.clone(), dispatch(state, claims, &headers, req)));
    let mut work = Box::pin(work);
    let started = tokio::time::Instant::now();
    stretch.set_base(started + state.mcp_deadline);
    loop {
        // A nested approval prompt stretches the deadline by the wait it allows (`stretch_deadline`); the sleep is re-armed on every wake.
        let due = started + state.mcp_deadline + Duration::from_millis(stretch.ms.load(std::sync::atomic::Ordering::SeqCst));
        tokio::select! {
            biased;
            r = &mut work => return r,
            // a prompt ended and refunded its stretch: recompute the due time
            () = stretch.changed.notified() => continue,
            () = tokio::time::sleep_until(due) => {
                if tokio::time::Instant::now() < started + state.mcp_deadline + Duration::from_millis(stretch.ms.load(std::sync::atomic::Ordering::SeqCst)) {
                    continue;
                }
                tracing::warn!("gateway /mcp request exceeded its overall deadline");
                deadline_hit.store(true, std::sync::atomic::Ordering::SeqCst);
                drop(work);
                return Err(Reason::GatewayTimeout);
            }
        }
    }
}

tokio::task_local! {
    /// How long the request's overall deadline is stretched by nested approval prompts (milliseconds).
    static DEADLINE_STRETCH: Arc<Stretch>;
}

/// Stretches this request's overall deadline by `by` (the longest a nested approval prompt may wait) until the guard drops, which keeps
/// only the time the wait actually took.
pub(super) fn stretch_deadline(by: Duration) -> DeadlineStretch {
    let cell = DEADLINE_STRETCH.try_with(Arc::clone).ok();
    let ms = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
    if let Some(c) = &cell {
        c.ms.fetch_add(ms, std::sync::atomic::Ordering::SeqCst);
        c.changed.notify_one();
    }
    DeadlineStretch { cell, ms, begun: std::time::Instant::now() }
}

/// The stretch of one request's deadline (milliseconds) and the wake-up that makes `run` recompute it when it changes. With the base
/// (`started + mcp_deadline`, set by `run`) it is also the request's `Deadline`: `base + ms`, recomputed whenever the stretch changes
/// because it is never stored (C10 D5).
#[derive(Default)]
struct Stretch {
    ms: std::sync::atomic::AtomicU64,
    changed: tokio::sync::Notify,
    base: std::sync::Mutex<Option<tokio::time::Instant>>,
}

impl Stretch {
    fn set_base(&self, at: tokio::time::Instant) {
        *self.base.lock().unwrap_or_else(|p| p.into_inner()) = Some(at);
    }

    /// The request's overall deadline right now: its base plus the stretch.
    fn deadline(&self) -> Option<tokio::time::Instant> {
        let base = (*self.base.lock().unwrap_or_else(|p| p.into_inner()))?;
        Some(base + Duration::from_millis(self.ms.load(std::sync::atomic::Ordering::SeqCst)))
    }
}

/// How long this request has before its overall deadline (stretches included); `None` outside a `/mcp` request. Zero once it has passed.
pub(super) fn deadline_remaining() -> Option<Duration> {
    let at = DEADLINE_STRETCH.try_with(|s| s.deadline()).ok()??;
    Some(at.saturating_duration_since(tokio::time::Instant::now()))
}

pub(super) struct DeadlineStretch {
    cell: Option<Arc<Stretch>>,
    ms: u64,
    begun: std::time::Instant,
}

impl Drop for DeadlineStretch {
    fn drop(&mut self) {
        if let Some(c) = &self.cell {
            let used = u64::try_from(self.begun.elapsed().as_millis()).unwrap_or(u64::MAX);
            c.ms.fetch_sub(self.ms.saturating_sub(used), std::sync::atomic::Ordering::SeqCst);
            c.changed.notify_one();
        }
    }
}

tokio::task_local! {
    /// Set by `run` when the request deadline elapsed (readable while the handler future is being dropped).
    static DEADLINE_HIT: Arc<std::sync::atomic::AtomicBool>;
}

async fn dispatch(
    state: &Arc<GatewayState>,
    claims: DelegationClaims,
    headers: &HeaderMap,
    req: RpcRequest,
) -> Result<Response, Reason> {
    match req.method.as_str() {
        m if m.starts_with("notifications/") => {
            admit_session(state, &claims, "mcp:session", false).await?;
            if m == "notifications/cancelled" {
                cancel_inflight(state, &claims, &req.params).await;
            }
            Ok(StatusCode::ACCEPTED.into_response())
        }
        "initialize" => {
            admit_session(state, &claims, "mcp:session", false).await?;
            let asked = req
                .params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&asked) {
                asked
            } else {
                MCP_PROTOCOL_VERSION
            };
            Ok(jsonrpc_result(
                req.id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "kubeclaw-gateway", "version": env!("CARGO_PKG_VERSION")}
                }),
            ))
        }
        "ping" => {
            admit_session(state, &claims, "mcp:session", false).await?;
            Ok(jsonrpc_result(req.id, json!({})))
        }
        "tools/list" => tools_list(state, claims, req.id).await,
        "tools/call" => tools_call(state, claims, headers, req).await,
        _ => Ok(jsonrpc_error(req.id, -32601, "method not found")),
    }
}

/// The LIVE `uses` of `via` (no snapshot in the token). An unregistered `via` is a
/// `via_unknown` refusal that writes the deny audit row like every other (spec §4.7 step 6).
async fn live_uses(
    state: &GatewayState,
    principal: PrincipalId,
    via: &str,
    audit_resource: &str,
    agent_run: Option<uuid::Uuid>,
) -> Result<registry::Uses, Reason> {
    let found = match via.split_once(':') {
        Some(("tool", name)) => registry::get_tool(&state.pool, name)
            .await
            .map(|m| m.map(|m| m.uses)),
        Some(("capability", name)) => registry::get_capability(&state.pool, name)
            .await
            .map(|m| m.map(|m| m.uses)),
        _ => Ok(None),
    }
    .map_err(|e| {
        tracing::error!(error = ?e, "gateway manifest read failed");
        Reason::Internal
    })?;
    match found {
        Some(mut u) => {
            bound_capabilities(state, via, &mut u);
            Ok(u)
        }
        None => Err(refuse(state, principal, via, audit_resource, Reason::ViaUnknown, agent_run).await),
    }
}

/// D2: a stored manifest over `MAX_USES_CAPABILITIES` keeps only its first 32 `uses.capabilities` in sorted order, for `tools/list` and
/// `tools/call` alike (the 33rd is `not_declared`). Warns once per (manifest, capability epoch).
fn bound_capabilities(state: &GatewayState, via: &str, uses: &mut registry::Uses) {
    let max = registry::MAX_USES_CAPABILITIES;
    if uses.capabilities.len() <= max {
        return;
    }
    let declared = uses.capabilities.len();
    uses.capabilities.sort();
    uses.capabilities.truncate(max);
    static SEEN: std::sync::Mutex<Option<std::collections::HashSet<(String, u64)>>> = std::sync::Mutex::new(None);
    let epoch = via.strip_prefix("capability:").map_or(0, |name| state.health.epoch(name));
    let first = {
        let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
        let set = seen.get_or_insert_with(Default::default);
        if set.len() >= 1024 {
            set.clear();
        }
        set.insert((via.to_string(), epoch))
    };
    if first {
        tracing::warn!(via = %via, declared, max, "uses.capabilities is over the cap; only the first {max} (sorted) are listed and callable");
    }
}

/// A claim-free identity token for `audience`, for a callee's LISTING only (every caller is a listing call, D6): a listing is cached per
/// (capability, principal, epoch), so it is taken with NO channel and NO conversation (both ""), the form service mode uses. A call's own
/// identity is `callee_identity`.
pub(crate) fn identity_for(state: &GatewayState, claims: &DelegationClaims, audience: &str) -> Result<String, Reason> {
    // Service mode: both context strings are "" (the identity token has no optional fields, §4.9).
    let (channel, conversation) = ("", "");
    state
        .keyring
        .mint_identity(
            &claims.sub,
            channel,
            conversation,
            audience,
            delegation_ttl(),
        )
        .map_err(|e| {
            tracing::error!(error = ?e, "minting an identity token failed");
            Reason::Internal
        })
}

/// The callee's identity token for `tools/call` (spec §4.9, D8): the ORIGINAL charged
/// principal (`claims.sub`), `channel_verified` from the ORIGINAL conversation's channel
/// (the delegation's `channel_instance`), filtered by the CALLEE's declaration, never the
/// caller's. The context follows the delegation's mode: service mode has no channel
/// (`ClaimsContext::Service`); a turn-mode delegation without a channel instance fails
/// closed rather than being treated as service mode. `tools/list` keeps the claim-free
/// `identity_for` (D7).
async fn callee_identity(
    state: &GatewayState,
    claims: &DelegationClaims,
    callee: &str,
    decl: Option<&IdentityClaimsDecl>,
) -> Result<String, ClaimsMintError> {
    let principal = uuid::Uuid::parse_str(&claims.sub)
        .map(PrincipalId)
        .map_err(|_| ClaimsMintError::PrincipalUnavailable)?;
    let context = match claims.mode {
        DelegationMode::Service => ClaimsContext::Service,
        DelegationMode::Turn | DelegationMode::Task => match claims.channel_instance.as_deref() {
            Some(ch) if !ch.is_empty() => ClaimsContext::Channel(ch),
            _ => {
                return Err(ClaimsMintError::Internal(anyhow::anyhow!(
                    "turn- or task-mode delegation has no channel instance (refusing: not service mode)"
                )))
            }
        },
    };
    let workload = format!("callee:{callee}");
    mint_workload_identity(WorkloadIdentityRequest {
        pool: &state.pool,
        keyring: &state.keyring,
        principal,
        context,
        conversation_ref: claims.conversation_ref.as_deref().unwrap_or(""),
        audience: callee,
        decl,
        ttl: delegation_ttl(),
        max_bytes: state.config.identity_token_max_bytes,
        workload: &workload,
        purpose: None,
    })
    .await
    .map(|minted| minted.token)
}

/// The most listing dials one `tools/list` runs at once (D2).
const LIST_CONCURRENCY: usize = 8;

async fn tools_list(
    state: &Arc<GatewayState>,
    claims: DelegationClaims,
    id: Value,
) -> Result<Response, Reason> {
    let (principal, channel) = admit_session(state, &claims, "mcp:tools/list", false).await?;
    let uses = live_uses(state, principal, &claims.via, "mcp:tools/list", run_of(&claims)).await?;
    // C3: in enforce mode a run lists only what it could call. Audit mode hides nothing; an ordinary turn is never scoped.
    let scope = list_scope(state, &claims, principal).await?;
    // qualified name -> every tool that produced it (collisions are detected over the full set).
    let mut producers: BTreeMap<String, Vec<McpTool>> = BTreeMap::new();
    // Decisions (DB, audited) run in order; the callee dials then run concurrently,
    // bounded by the declared set, so one slow callee costs one timeout, not N.
    let mut dials = Vec::new();
    for y in &uses.capabilities {
        let Some(cap) = registry::get_capability(&state.pool, y)
            .await
            .map_err(|e| {
                tracing::error!(error = ?e, "gateway manifest read failed");
                Reason::Internal
            })?
        else {
            continue; // an unregistered Y is skipped before any decision
        };
        // One audited decision per Y; a refusal skips Y (token-level failures were caught above).
        if let Err(reason) = admit_target(
            state,
            &claims,
            principal,
            &channel,
            &Target::Capability(y.clone()),
            None,
        )
        .await
        {
            if reason == Reason::Internal {
                tracing::error!(capability = ?y, "gateway tools/list: the decision failed internally; capability skipped (fail closed)");
            }
            continue;
        }
        // G6c breaker: the audited decision above still ran (audit rows are unchanged); an unreachable capability is
        // simply not dialled. `degraded`/`unknown` are dialled.
        if state.health.is_unreachable(y) {
            tracing::debug!(capability = ?y, "gateway tools/list: capability health is unreachable; not dialled");
            continue;
        }
        dials.push((y.clone(), cap));
    }
    // D2: each listing comes from the shared cache (10 s TTL, single-flight, 2 s failure memo), at most 8 dials at once. The identity of
    // a listing carries no channel or conversation (D6), which is what makes the cache key complete.
    let (st, cl) = (&**state, &claims);
    let listed: Vec<_> = futures::stream::iter(dials)
        .map(|(y, cap)| async move {
            let result = super::listing::cached_listing(st, cl, principal, &y, &cap).await;
            (y, cap, result)
        })
        .buffer_unordered(LIST_CONCURRENCY)
        .collect()
        .await;
    for (y, cap, result) in listed {
        match result {
            Ok(listing) => {
                let tools = listing.report.tools.clone();
                for item in crate::turn::tools::unmatched_items(&cap.approval_tools, &tools) {
                    tracing::warn!(capability = %y, item = %item, "approval_tools item matches no tool in this listing");
                }
                for (qualified, t) in
                    crate::capability::tool_policy::admit_capability_tools(&y, cap.tools.as_ref(), tools).kept
                {
                    producers.entry(qualified).or_default().push(t);
                }
            }
            // Fail open on enumeration (fail closed per call), as for hooks. The failure was logged and observed by the listing.
            Err(super::listing::ResolveFailure::Internal) => {
                tracing::warn!(capability = ?y, "gateway tools/list: a capability's listing failed internally (identity mint); skipped");
            }
            Err(_) => tracing::debug!(capability = ?y, "gateway tools/list: a capability was unreachable; skipped"),
        }
    }
    // Two tools qualifying to the same name are BOTH omitted (mirrors the turn loop's collision rule); collisions are judged over the
    // full set, so the run scope filters only AFTER them (an out-of-scope producer still collides with an in-scope one).
    let tools: Vec<Value> = producers
        .into_iter()
        .filter(|(_, v)| v.len() == 1)
        .filter(|(name, _)| scope.as_ref().is_none_or(|s| s.verdict(name) == super::scope::ScopeVerdict::InScope))
        .map(|(name, mut v)| {
            let t = v.remove(0);
            // The gateway view forwards `title` and `annotations` verbatim: the admin surface's size caps do not apply here.
            let mut item = json!({"name": name, "description": t.description, "inputSchema": t.input_schema});
            // MCP `title`, `outputSchema` and `annotations`, verbatim and only when the callee listed them. Annotations are untrusted hints.
            for (key, value) in [("title", t.title.map(Value::String)), ("outputSchema", t.output_schema), ("annotations", t.annotations)] {
                if let Some(value) = value {
                    item[key] = value;
                }
            }
            item
        })
        .collect();
    Ok(jsonrpc_result(id, json!({"tools": tools})))
}

/// The run scope `tools/list` filters by: `Some` only in enforce mode for a call inside an agent run. A missing run row is `BadToken`.
async fn list_scope(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
) -> Result<Option<super::scope::RunScope>, Reason> {
    let Some(run) = run_of(claims).filter(|_| state.config.run_scope == super::scope::ScopeMode::Enforce) else {
        return Ok(None);
    };
    match super::scope::load_run_scope(&state.pool, run, principal.0).await {
        Ok(Some(s)) => Ok(Some(s)),
        Ok(None) => Err(refuse(state, principal, &claims.via, "mcp:tools/list", Reason::BadToken, Some(run)).await),
        Err(e) => {
            tracing::error!(error = ?e, "gateway run scope read failed");
            Err(Reason::Internal)
        }
    }
}

/// The most guard hops a `/mcp` call may already carry (C8): a call whose delegation has `guard_hops` above this is refused
/// `guard_chain_too_deep` before any guard runs. Hops 1 and 2 are judged; the call that would be hop 3 is refused.
pub(crate) const MAX_GUARD_HOPS: u8 = 2;

/// The audit identity and the self-skip of a `/mcp` guard pass (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.7).
pub(crate) struct GatewayGuardIds {
    /// `authz_audit.turn_id`: `task:<task_id>` under a task delegation, else the delegation's turn id.
    pub audit_id: String,
    /// `authz_audit.via`: `gateway:<claims.via>`, so a gateway row is told apart from a `channel:<instance>` row.
    pub audit_via: String,
    /// The calling capability, whose own guard never guards its own call (an exact name, not a prefix); `None` for a `tool:` caller.
    pub skip_capability: Option<String>,
}

pub(crate) fn gateway_guard_ids(claims: &DelegationClaims) -> GatewayGuardIds {
    GatewayGuardIds {
        audit_id: match (&claims.task_id, &claims.turn_id) {
            (Some(task), _) => format!("task:{task}"),
            (None, Some(turn)) => turn.clone(),
            // C8: a service call has neither; it is `service:<capability>` (empty for a `via` that is not a capability, which
            // `guard_phase` refuses before any row is written).
            (None, None) => match (claims.mode, claims.via.strip_prefix("capability:")) {
                (DelegationMode::Service, Some(cap)) if !cap.is_empty() => format!("service:{cap}"),
                _ => String::new(), // unreachable for a turn or task delegation (the shape rules require one)
            },
        },
        audit_via: format!("gateway:{}", claims.via),
        skip_capability: claims.via.strip_prefix("capability:").map(str::to_string),
    }
}

/// The guard environment of a `/mcp` guard phase; the call phase and the result phase share it, so they cannot drift.
fn mcp_guard_env(state: &GatewayState) -> GuardEnv<'_> {
    GuardEnv {
        pool: &state.pool,
        policy: state.policy.as_ref(),
        keyring: &state.keyring,
        capabilities: state.capabilities.as_ref(),
        health: &state.health,
        token_ttl: delegation_ttl(),
        identity_token_max_bytes: state.config.identity_token_max_bytes,
    }
}

/// The guard subject of a `/mcp` guard phase (shared by the call phase and the result phase): the guarded principal, the call's
/// channel, hops, audit identity and the caller's own guard to skip.
fn mcp_guard_subject<'a>(
    claims: &'a DelegationClaims,
    principal: PrincipalId,
    ids: &'a GatewayGuardIds,
    granted: &'a (dyn Fn(&CapabilityRow, u8) -> anyhow::Result<Option<String>> + Sync),
) -> GuardSubject<'a> {
    GuardSubject {
        principal,
        channel_instance: claims.channel_instance.as_deref(),
        judged_hops: claims.guard_hops.unwrap_or(0),
        conversation_ref: claims.conversation_ref.as_deref().unwrap_or(""),
        audit_id: ids.audit_id.clone(),
        audit_via: ids.audit_via.clone(),
        call_turn_id: claims.turn_id.as_deref(),
        agent_run: run_of(claims),
        // A nested call is made by a capability's pod, never as an inner call of a run the coordinator drives: no `own_runs` row is in
        // scope for it, in the call phase or the result phase.
        started_via: None,
        skip_capability: ids.skip_capability.as_deref(),
        rejudge_skip: None,
        granted_delegation: granted,
        turn: None,
    }
}

/// The delegation of a `granted` guard row: a child of the caller's delegation `parent` (same user and context, `via` the guard,
/// depth + 1); a depth overflow or a mint error is that row's failure (`skip_row`). A guard without `uses` gets none.
fn granted_minter<'a>(
    state: &'a GatewayState,
    claims: &'a DelegationClaims,
    parent: &'a str,
) -> impl Fn(&CapabilityRow, u8) -> anyhow::Result<Option<String>> + Sync + 'a {
    let child_depth = claims.depth.checked_add(1);
    move |row: &CapabilityRow, hops: u8| -> anyhow::Result<Option<String>> {
        if row.uses.is_empty() {
            return Ok(None);
        }
        let depth = child_depth.ok_or_else(|| anyhow::anyhow!("delegation depth overflow"))?;
        mint_child(state, claims, &row.name, depth, parent, Some(hops)).map(Some)
    }
}

/// Whether the `/mcp` guards (call phase and result phase alike) judge a call under `claims`. A service-mode call is a capability
/// acting as itself (C8): guarded as `svc:<capability>` with no channel, unless `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` restores the
/// old skip. `Err(BadToken)` for a service `via` that is not a capability, which has no audit identity (never audit with "").
fn guards_apply(state: &GatewayState, claims: &DelegationClaims) -> Result<bool, Reason> {
    // Exhaustive on purpose: a new delegation mode must choose guarded or not here (compile error), never fall open.
    match claims.mode {
        DelegationMode::Service if !state.service_guards => Ok(false),
        DelegationMode::Service if gateway_guard_ids(claims).audit_id.is_empty() => Err(Reason::BadToken),
        DelegationMode::Service | DelegationMode::Turn | DelegationMode::Task => Ok(true),
    }
}

/// Shows a user-mode `/mcp` call to every `on_tool_call` guard in scope (see `hooks::run_gateway_tool_call_hooks`).
#[allow(clippy::too_many_arguments)]
async fn run_mcp_guards(
    state: &GatewayState,
    headers: &HeaderMap,
    claims: &DelegationClaims,
    principal: PrincipalId,
    name: &str,
    capability: &str,
    raw_tool: &str,
    arguments: &Value,
) -> anyhow::Result<hooks::ToolCallOutcome> {
    let ids = gateway_guard_ids(claims);
    let parent = extract_token(headers).unwrap_or_default();
    let granted = granted_minter(state, claims, &parent);
    let env = mcp_guard_env(state);
    let subject = mcp_guard_subject(claims, principal, &ids, &granted);
    // The guards run inside the request deadline (C10 D5): hold it open by the longest guard budget while they run. The stretch refunds
    // what they did not use, also when this future is dropped (a D7 cancel, a turn end).
    // The budget is computed on the first-pass subject by design: its guards are a superset of the second pass's (the rewriter is left
    // out there), so the bound is conservative.
    let longest = hooks::max_gateway_guard_budget(&env, &subject, hooks::HookKind::OnToolCall).await?;
    // A rewritten call runs the guards twice, so the stretch covers two passes; it refunds what the guards did not use.
    let _stretch = (!longest.is_zero()).then(|| stretch_deadline(longest * 2));
    hooks::run_gateway_tool_call_hooks(&env, &subject, name, capability, raw_tool, arguments, &claims.scope).await
}

/// The `/mcp` refusal for a call a guard asked to hold for the user's approval (docs/specs/2026-11-12-v2-tool-call-ask.md 4.5): a
/// workload has no human to ask.
pub fn workload_ask_refusal(capability: &str) -> String {
    format!("tool call refused: guard {capability} requires user approval, which a workload cannot give")
}

/// `isError` text of a call whose tool the callee's complete listing does not show (N1 step 7).
const TEXT_UNKNOWN_TOOL: &str = "unknown tool";
/// `isError` text of a call whose tool definition could not be fetched (the listing failed, timed out or was cut short).
const TEXT_TOOL_UNVERIFIED: &str = "could not verify the tool definition";
/// C10 D7: `isError` text of a call its own caller cancelled with `notifications/cancelled`.
const TEXT_CLIENT_CANCELLED: &str = "the caller cancelled the call";
/// `isError` text of a call whose turn or task ended while it was in flight.
pub(super) const TEXT_CALL_CANCELLED: &str = "capability call cancelled: the turn ended";
/// `isError` text of a call to a capability the circuit breaker holds `unreachable` (N1 step 6).
const TEXT_CAPABILITY_UNAVAILABLE: &str = "capability unavailable";
/// The `code` of a nested call's `tool.finished` (open-ended: model-call codes are FailureCodes, these are gateway outcomes).
const CODE_CALLEE_ERROR: &str = "callee_error";
/// The `code` (and metric outcome, and audit reason) of a call whose turn or task ended while it was in flight.
pub(super) const CODE_CANCELLED: &str = "cancelled";
/// C10 D7: the `code` of a call its own caller cancelled with `notifications/cancelled`; distinct from `CODE_CANCELLED`.
const CODE_CLIENT_CANCELLED: &str = "client_cancelled";
const CODE_GUARD_REFUSED: &str = "guard_refused";
const CODE_GUARD_CHAIN_TOO_DEEP: &str = "guard_chain_too_deep";
/// `isError` text of a call past the guard hop limit (C8).
const TEXT_GUARD_CHAIN_TOO_DEEP: &str = "guard_chain_too_deep: the guard call chain is too deep";
const CODE_APPROVAL_REQUIRED: &str = "approval_required";
/// C10 D5: the request deadline left less than `DIAL_FLOOR` once the guards finished.
const CODE_DEADLINE: &str = "deadline";
const TEXT_DEADLINE: &str = "the call had no time left after its guards";
/// C10 D5: the dial did not answer within the time the request deadline left it.
const CODE_CALL_TIMED_OUT: &str = "timed_out";
const TEXT_CALL_TIMED_OUT: &str = "the capability did not answer in time";
/// The least time a dial is given (spec D5): below it the call ends without dialling.
const DIAL_FLOOR: Duration = Duration::from_secs(2);

/// A `tools/call` that ended before the dial: a refusal rendered as an HTTP error, or an `isError` result (JSON-RPC 200).
pub(super) enum Early {
    Reason(Reason),
    Result(Value),
    /// An isError result that also says why, for the activity event (`code`, and which admission stop refused it).
    Tagged { value: Value, code: &'static str, by: Option<RefusedBy> },
}

impl From<Reason> for Early {
    fn from(r: Reason) -> Self {
        Early::Reason(r)
    }
}

/// What step 3 of N1 resolved: the call's qualified name, the callee `y`, its raw tool name, its manifest and the arguments.
pub(super) struct CallPlan {
    pub(super) name: String,
    pub(super) y: String,
    pub(super) raw: String,
    pub(super) cap: registry::CapabilityManifest,
    pub(super) resource: String,
    pub(super) arguments: Value,
    /// The nested output rules' outcome for this call (set at step 13; the activity event reads it).
    filtered: crate::output_rules::Filtered,
}

/// C10 D7: ends the in-flight call of the notifying caller named by `params.requestId`. The key is built from the notifier's own
/// claims, so a foreign, unknown, finished or mistyped id finds nothing; the reply is 202 either way. A call this replica does not
/// hold may live on a peer, so a miss, when other coordinators run, broadcasts the key's hash on `kc_mcp_cancel` from a detached task bounded to 2 s (HA R6; best effort, advisory: no poll, no retry).
/// Only task and service scopes broadcast: a turn-scope cancel is a `/mcp` POST with a turn token, which the forward step (HA R10) sends to
/// the turn's owner, so a miss there means the call is gone.
async fn cancel_inflight(state: &GatewayState, claims: &DelegationClaims, params: &Value) {
    let key = params.get("requestId").and_then(|id| super::inflight::key_for(claims, id));
    if let Some(key) = key {
        // A turn-scope cancel never broadcasts (HA-D21): the forward step already carried this POST to the turn's owner, which holds the call.
        if !state.inflight.cancel(&key)
            && state.broadcast_cancel
            && claims.mode != DelegationMode::Turn
        {
            // Detached and bounded: the 202 never waits on the database (a saturated pool would hold it for the acquire timeout).
            let pool = state.pool.clone();
            let payload = <crate::signal_bus::McpCancelTopic as crate::signal_bus::Topic>::encode(&super::inflight::key_hash(&key));
            tokio::spawn(async move {
                let send = kubeclaw_store::signal::notify_pool(&pool, kubeclaw_store::signal::Channel::McpCancel, &payload);
                if tokio::time::timeout(std::time::Duration::from_secs(2), send).await.is_err() {
                    tracing::debug!("kc_mcp_cancel notify timed out");
                }
            });
        }
    }
}

async fn tools_call(
    state: &Arc<GatewayState>,
    claims: DelegationClaims,
    headers: &HeaderMap,
    req: RpcRequest,
) -> Result<Response, Reason> {
    let id = req.id.clone();
    // C10 D7: registered before step 7; a duplicate live id runs unregistered. The guard removes the entry when the call ends.
    let registration = super::inflight::key_for(&claims, &id).and_then(|k| state.inflight.register(k));
    let cancel = registration.as_ref().map(|r| r.token.clone());
    let out = tools_call_steps(state, &claims, headers, req, cancel).await;
    drop(registration);
    match out {
        Ok(value) | Err(Early::Result(value)) | Err(Early::Tagged { value, .. }) => Ok(jsonrpc_result(id, value)),
        Err(Early::Reason(reason)) => Err(reason),
    }
}

/// `tools/call` in the order of docs/specs/2026-12-07-v2-tool-execution-hardening.md N1: a refusal before step 8 (the charge) spends no quota and
/// no nested budget.
async fn tools_call_steps(
    state: &Arc<GatewayState>,
    claims: &DelegationClaims,
    headers: &HeaderMap,
    req: RpcRequest,
    cancel: Option<tokio_util::sync::CancellationToken>,
) -> Result<Value, Early> {
    let started = std::time::Instant::now();
    // Step 1: body, auth, pool (done by `run`); step 2: the session, depth and mode (the callee's token will be depth + 1).
    let (principal, channel) = admit_session(state, claims, "mcp:tools/call", true).await?;
    guard_hops_gate(state, claims, principal).await?;
    // Step 3: declared `uses`, name resolution, the reserved-hook check, the manifest and `allow`.
    let plan = plan_call(state, claims, principal, &req.params).await?;
    // Step 14 (metrics): from here the call has a callee, and every exit is counted exactly once.
    let mut metric = CallMetric::new(&plan.y, started);
    let out = checked_call(state, claims, headers, principal, &channel, plan, cancel).await;
    metric.finish(&out);
    out
}

/// C8: a service-mode call, or a task-mode call on a task delegation fetched with the capability's own service token, from a capability that declares a hook the nested
/// guard phases dispatch (`on_tool_call` or `on_tool_result`, any scope, granted guards included; see [`declares_a_nested_guard`])
/// must carry the `guard_hops` claim, which only a delegation minted for a guard's hook call (or derived from one) has. Without it the
/// call is the guard's OWN service token (or a task delegation fetched with it), which would reset the hop count and let a guard chain
/// run unbounded: refused 403 `guard_hops_required`. Turn mode is not gated; it needs a live user turn. Applies only with the switch on.
async fn guard_hops_gate(state: &GatewayState, claims: &DelegationClaims, principal: PrincipalId) -> Result<(), Reason> {
    // Task mode is gated only in the shape `POST /v1/tasks/:id/delegation` mints from a capability's own token (depth 1, `capability:` via);
    // a job-derived chain (a child of a tool Job's delegation, depth 2) is not that and carries no hops legitimately.
    let own_task = claims.mode == DelegationMode::Task && claims.depth == 1 && claims.via.starts_with("capability:");
    if !(claims.mode == DelegationMode::Service || own_task) || !state.service_guards || claims.guard_hops.is_some() {
        return Ok(());
    }
    let run = run_of(claims);
    let guarded = match claims.via.split_once(':') {
        Some(("capability", name)) => match registry::get_capability(&state.pool, name).await {
            Ok(m) => m.is_some_and(|m| declares_a_nested_guard(&m.hooks)),
            Err(e) => {
                tracing::error!(error = ?e, "gateway manifest read failed");
                return Err(Reason::Internal);
            }
        },
        _ => false,
    };
    if guarded {
        return Err(refuse(state, principal, &claims.via, "mcp:tools/call", Reason::GuardHopsRequired, run).await);
    }
    Ok(())
}

/// Whether `hooks` declare a hook the nested `/mcp` guard phases dispatch: `on_tool_call` (the call phase) or `on_tool_result` (the
/// result phase), either spelling. A call such a capability makes while it is being called as a guard of either phase must carry the
/// hop count it was handed, or two guards could call each other without bound.
fn declares_a_nested_guard(hooks: &[String]) -> bool {
    use kubeclaw_store::hook_names::{declared_spelling, HookKind};
    [HookKind::OnToolCall, HookKind::OnToolResult].into_iter().any(|k| declared_spelling(hooks, k).is_some())
}

/// Steps 4-13 of a call whose callee is known.
async fn checked_call(
    state: &Arc<GatewayState>,
    claims: &DelegationClaims,
    headers: &HeaderMap,
    principal: PrincipalId,
    channel: &Option<kubeclaw_store::ChannelInstanceId>,
    mut plan: CallPlan,
    cancel: Option<tokio_util::sync::CancellationToken>,
) -> Result<Value, Early> {
    // Step 4: the check phase (declared, target known, `authorize`).
    let target = Target::Capability(plan.y.clone());
    super::admit_target_check(state, claims, principal, channel, &target).await?;
    // C8: a call already past the guard hop limit is refused before anything is charged or any guard runs.
    if claims.guard_hops.is_some_and(|h| h > MAX_GUARD_HOPS) {
        return Err(tool_exit(state, claims, principal, &plan, CODE_GUARD_CHAIN_TOO_DEEP, TEXT_GUARD_CHAIN_TOO_DEEP).await);
    }
    // Step 5: run and API-key scope (C3). Spends nothing.
    check_run_scope(state, claims, principal, &plan).await?;
    // Step 6: the circuit breaker. An unreachable capability is refused before the listing and the charge; nothing is dialled.
    if state.health.is_unreachable(&plan.y) {
        return Err(tool_exit(state, claims, principal, &plan, "capability_unavailable", TEXT_CAPABILITY_UNAVAILABLE).await);
    }
    // Step 7: the tool as the callee lists it, and its arguments against that schema. A pinned tool re-lists on every call, so first a
    // non-consuming look at the charge: a caller the charge would refuse never forces that dial (C10 D4).
    if plan.cap.tools.as_ref().is_some_and(|p| p.pins.contains_key(&plan.raw)) {
        super::precheck_target_charge(state, claims, principal, channel, QuotaKind::ToolInvocation).await?;
    }
    let listed = listed_tool(state, claims, principal, &plan).await?;
    let tool = &listed.tool;
    let check = crate::turn::tools::ToolArgsCheck::default();
    check_arguments(state, claims, principal, &plan, tool, &check).await?;
    // C10 D7: a call cancelled while it was listed spends nothing.
    if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Err(tool_exit(state, claims, principal, &plan, CODE_CLIENT_CANCELLED, TEXT_CLIENT_CANCELLED).await);
    }
    // Step 8: the charge (nested budget, then the `tool_invocation` quota against `sub`).
    super::admit_target_charge(state, claims, principal, channel, Some(QuotaKind::ToolInvocation)).await?;
    // Step 14: activity. A nested turn-mode call is visible from the charge on, with the arguments as the caller sent them.
    let activity = NestedActivity::started(state, claims, &plan);
    // C10 D7: the guards, the prompt and the dial run until the caller cancels them (the turn or task end watch is inside the dial).
    // The losing future is dropped first: a guard stretch refunds on drop, the dial sends the callee `notifications/cancelled`.
    let cancelled = async {
        match &cancel {
            Some(c) => c.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let ran = tokio::select! {
        biased;
        () = cancelled => None,
        out = after_charge(state, claims, headers, principal, &mut plan, &listed, &check) => Some(out),
    };
    let out = match ran {
        Some(out) => out,
        None => Err(tool_exit(state, claims, principal, &plan, CODE_CLIENT_CANCELLED, TEXT_CLIENT_CANCELLED).await),
    };
    if let Some(a) = activity {
        a.finished(&out, plan.filtered);
    }
    out
}

/// N1 step 5: a nested call from an agent run must be in the run's `effective_tools` (unless the run is a direct tool call) and in
/// its API key's `tool_scope`. `audit` mode writes one allow row for the would-be refusal and lets the call continue. An ordinary
/// turn (no `agent_run`) is not scoped and reads nothing.
async fn check_run_scope(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    plan: &CallPlan,
) -> Result<(), Early> {
    let Some(run) = run_of(claims) else {
        return Ok(());
    };
    let scope = match super::scope::load_run_scope(&state.pool, run, principal.0).await {
        Ok(Some(s)) => s,
        Ok(None) => return Err(Early::Reason(refuse(state, principal, &claims.via, &plan.resource, Reason::BadToken, Some(run)).await)),
        Err(e) => {
            tracing::error!(error = ?e, "gateway run scope read failed");
            return Err(Early::Reason(Reason::Internal));
        }
    };
    let (reason, audit_code) = match scope.verdict(&plan.name) {
        super::scope::ScopeVerdict::InScope => return Ok(()),
        super::scope::ScopeVerdict::OutsideRun => (Reason::OutsideRunScope, "outside_run_scope_audit"),
        super::scope::ScopeVerdict::OutsideKey => (Reason::OutsideKeyScope, "outside_key_scope_audit"),
    };
    if state.config.run_scope == super::scope::ScopeMode::Enforce {
        return Err(Early::Reason(refuse(state, principal, &claims.via, &plan.resource, reason, Some(run)).await));
    }
    let noted =
        kubeclaw_store::audit::write_gateway_audit_note(&state.pool, principal.0, &claims.via, &plan.resource, audit_code, Some(run)).await;
    if let Err(e) = noted {
        tracing::error!(error = ?e, "writing the run scope audit note failed; failing closed");
        return Err(Early::Reason(Reason::Internal));
    }
    Ok(())
}

/// `kubeclaw_gateway_tool_calls_total` / `_seconds` (N1 step 14): ONE observation per `/mcp tools/call` exit from the check phase on.
/// A handler dropped before its exit records `gateway_timeout` when `run`'s deadline fired, else `client_closed`.
struct CallMetric {
    capability: String,
    started: std::time::Instant,
    done: bool,
}

impl CallMetric {
    fn new(capability: &str, started: std::time::Instant) -> Self {
        CallMetric { capability: capability.to_string(), started, done: false }
    }

    fn record(&mut self, outcome: &str) {
        self.done = true;
        super::metrics::record_tool_call(&self.capability, outcome, self.started.elapsed());
    }

    fn finish(&mut self, out: &Result<Value, Early>) {
        let outcome = match out {
            Ok(v) if v["isError"] == true => CODE_CALLEE_ERROR,
            Ok(_) => "ok",
            Err(Early::Result(_)) => CODE_CALLEE_ERROR,
            Err(Early::Tagged { code, .. }) => code,
            Err(Early::Reason(r)) => r.code(),
        };
        self.record(outcome);
    }
}

impl Drop for CallMetric {
    fn drop(&mut self) {
        if !self.done {
            let deadline = DEADLINE_HIT.try_with(|f| f.load(std::sync::atomic::Ordering::SeqCst)).unwrap_or(false);
            self.record(if deadline { Reason::GatewayTimeout.code() } else { "client_closed" });
        }
    }
}

/// After the charge: step 10 (static half) the static gate, then step 9 the guards, then step 11 the dial.
async fn after_charge(
    state: &Arc<GatewayState>,
    claims: &DelegationClaims,
    headers: &HeaderMap,
    principal: PrincipalId,
    plan: &mut CallPlan,
    listed: &ListedTool,
    check: &crate::turn::tools::ToolArgsCheck,
) -> Result<Value, Early> {
    // N1 (amended 2026-12-07): while no prompt is possible the static gate is refused before the guards; when one is (C7: a user's live
    // Inbound turn, see `nested_approval`) the static gate and a guard's ask both prompt, after the guards.
    let nested = nested_approval::possible(state, claims, headers);
    let gated = registry::approval_list_gates(&plan.cap.approval_tools, &plan.raw);
    // Step 10 (static half): a tool its capability gates behind /approve cannot be called by a workload that has nobody to ask.
    if gated && nested.is_none() {
        return Err(super::refuse_approval_required(state, claims, principal, &format!("{}__{}", plan.y, plan.raw)).await.into());
    }
    // Step 9: the `on_tool_call` guards (a guard that asks for approval is refused at the end of that phase unless a prompt is possible),
    // then the schema check again after a rewrite (the same `check`, so the schema compiles once per call).
    let (guard_note, asked) = guard_phase(state, headers, claims, principal, plan, nested.is_some()).await?;
    if guard_note.is_some() {
        check_arguments(state, claims, principal, plan, &listed.tool, check).await?;
    }
    // Step 10 (prompt half): the user decides on the call as it will be dialled.
    if let Some(n) = nested.as_ref().filter(|_| gated || !asked.is_empty()) {
        nested_approval::gate(state, claims, principal, plan, n, &nested_approval::Hold { statically_gated: gated, asked: &asked, rewritten_by: guard_note.as_deref() }).await?;
    }
    // The result guards' budget is read before the dial, so that once the callee answers their stretch is taken with no await first.
    let result_budget = result_guard_budget(state, headers, claims, principal).await?;
    // Step 11: the dial.
    let dialled = dial_call(state, claims, headers, principal, plan, guard_note.clone(), listed).await?;
    if !dialled.callee_answered {
        // A gateway-made result carries the mark only for the structured-content mismatch, which the first pass already changed.
        let mut value = dialled.value;
        if plan.filtered != crate::output_rules::Filtered::None {
            super::nested_rules::mark_filtered(&mut value);
        }
        return Ok(value);
    }
    // The `on_tool_result` guards judge what the callee answered before the caller gets it (a gateway-made result is never shown).
    result_guard_phase(state, headers, claims, principal, plan, guard_note.as_deref(), result_budget, dialled.value).await
}

/// The longest `on_tool_result` budget among the guards a nested result may be shown to (zero when the result phase will not run):
/// every manifest declaring the hook, less the caller's own, as `max_gateway_guard_budget` reads them, less the rows its scope never dials (an `own_runs` row, an unreadable one). It is read before the dial (a
/// manifest read after a callee that answered just inside the request deadline could outlast it); a read error is `Internal`.
async fn result_guard_budget(
    state: &GatewayState,
    headers: &HeaderMap,
    claims: &DelegationClaims,
    principal: PrincipalId,
) -> Result<Duration, Early> {
    if !matches!(guards_apply(state, claims), Ok(true)) {
        return Ok(Duration::ZERO);
    }
    let ids = gateway_guard_ids(claims);
    let parent = extract_token(headers).unwrap_or_default();
    let granted = granted_minter(state, claims, &parent);
    let subject = mcp_guard_subject(claims, principal, &ids, &granted);
    hooks::max_gateway_guard_budget(&mcp_guard_env(state), &subject, hooks::HookKind::OnToolResult).await.map_err(|e| {
        tracing::error!(error = ?e, "gateway on_tool_result budget read failed");
        Early::Reason(Reason::Internal)
    })
}

/// How long the result phase stretches the request deadline: twice the longest result guard budget, the call phase's rule (each
/// guard runs under its own budget, concurrently, so one pass lasts at most `longest`); `None` when no result guard may run.
fn result_stretch(longest: Duration) -> Option<Duration> {
    (!longest.is_zero()).then(|| longest.saturating_mul(2))
}

/// The `on_tool_result` guards over a nested result the callee answered (docs/specs/2026-12-29-v2-nested-result-guards.md 5.1), with
/// the call phase's selection (`guards_apply`, `mcp_guard_env`, `mcp_guard_subject`). `value` is the result after the structured check,
/// the nested rules and the rewrite note. A pass returns it; a replacement goes through the nested rules again and keeps the original
/// `isError`; a withhold (deny, closed failure, ambiguous replace, a withheld replacement) is the fixed text, tagged `guard_refused`; a
/// result the first rule pass withheld stays the fixed withheld form whatever the guards answered. An infrastructure error is
/// `Internal` (500, no result). On no path but a pass does `value` reach the caller.
///
/// `longest` is `result_guard_budget`'s read: the guards run inside the request deadline (C10 D5), so the phase first holds it open by
/// `result_stretch(longest)`, with no await before; the stretch lives to the end of the function and refunds what the guards did not use,
/// also when this future is dropped (a cancel, a turn end).
#[allow(clippy::too_many_arguments)]
async fn result_guard_phase(
    state: &GatewayState,
    headers: &HeaderMap,
    claims: &DelegationClaims,
    principal: PrincipalId,
    plan: &mut CallPlan,
    guard_note: Option<&str>,
    longest: Duration,
    value: Value,
) -> Result<Value, Early> {
    let _stretch = result_stretch(longest).map(stretch_deadline);
    match guards_apply(state, claims) {
        Ok(true) => {}
        Ok(false) => {
            let mut value = value;
            if delivered_filtered(plan.filtered, GuardKind::None, crate::output_rules::Filtered::None) {
                super::nested_rules::mark_filtered(&mut value);
            }
            return Ok(value);
        }
        // `guard_phase` refused this call before the charge, so it never reaches here; fail closed all the same.
        Err(reason) => {
            tracing::error!(reason = reason.code(), "gateway on_tool_result phase reached for an unguardable call; failing closed");
            return Err(Reason::Internal.into());
        }
    }
    let ids = gateway_guard_ids(claims);
    let parent = extract_token(headers).unwrap_or_default();
    let granted = granted_minter(state, claims, &parent);
    let env = mcp_guard_env(state);
    let subject = mcp_guard_subject(claims, principal, &ids, &granted);
    let call = hooks::GatewayResult {
        tool: &plan.name,
        capability: &plan.y,
        raw_tool: &plan.raw,
        calling_capability: ids.skip_capability.as_deref(),
        result: &value,
        scope: &claims.scope,
        filtered: plan.filtered != crate::output_rules::Filtered::None,
    };
    let guarded = match hooks::run_gateway_tool_result_hooks(&env, &subject, &call).await {
        Ok(g) => g,
        Err(e) => {
            tracing::error!(error = ?e, capability = ?plan.y, "gateway on_tool_result guard phase failed");
            return Err(Reason::Internal.into());
        }
    };
    // A nested result has no user turn to carry a notice: dropped and counted in every mode, never delivered or logged with its text.
    super::metrics::record_nested_result_notice_dropped(guarded.notices.len() as u64);
    drop(guarded.notices);
    let kind = match &guarded.verdict {
        hooks::ToolResultVerdict::Pass => GuardKind::Passed,
        hooks::ToolResultVerdict::Replaced(_) => GuardKind::Replaced,
        hooks::ToolResultVerdict::Withheld(_) => GuardKind::Withheld,
    };
    let (verdict, second_pass) =
        super::nested_rules::filter_nested_replacement(state, claims, principal, &plan.name, guarded.verdict).await;
    let withheld = matches!(verdict, hooks::ToolResultVerdict::Withheld(_));
    let first_pass = plan.filtered;
    plan.filtered = first_pass.max(second_pass);
    let mut value = guarded_value(value, verdict, first_pass, guard_note);
    if delivered_filtered(first_pass, kind, second_pass) {
        super::nested_rules::mark_filtered(&mut value);
    }
    if withheld {
        return Err(Early::Tagged { value, code: CODE_GUARD_REFUSED, by: Some(RefusedBy::Guard) });
    }
    Ok(value)
}

/// What the result guards answered, before the second rule pass over a replacement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuardKind {
    /// No guard phase ran.
    None,
    Passed,
    Replaced,
    Withheld,
}

/// Whether the nested rules changed the text the caller receives: a first-pass withhold always (the caller gets the rules' fixed
/// withheld form), else the first pass when no guard ran or the guards passed, the second pass over a replacement, and never over a
/// guard's own withheld text.
fn delivered_filtered(first: crate::output_rules::Filtered, guard: GuardKind, second: crate::output_rules::Filtered) -> bool {
    use crate::output_rules::Filtered;
    first == Filtered::Withheld
        || match guard {
            GuardKind::None | GuardKind::Passed => first != Filtered::None,
            GuardKind::Replaced => second != Filtered::None,
            GuardKind::Withheld => false,
        }
}

/// What the caller gets once the result guards decided: the verdict applied, the fixed withheld form when the first rule pass
/// withheld the result (a guard's replacement never brings text back), then the rewrite note again (a no-op when it already leads).
fn guarded_value(
    value: Value,
    verdict: hooks::ToolResultVerdict,
    first_pass: crate::output_rules::Filtered,
    guard_note: Option<&str>,
) -> Value {
    let mut value = hooks::apply_verdict(value, verdict);
    if first_pass == crate::output_rules::Filtered::Withheld {
        value = crate::output_rules::withheld_value(crate::output_rules::Shape::McpResult);
    }
    if let Some(by) = guard_note {
        hooks::prepend_modified_note(&mut value, by);
    }
    value
}

/// The `tool.started` / `tool.finished` pair of a nested gateway call (spec C2-6). Only a call with a turn id publishes (turn mode and
/// agent runs); task and service mode carry none and publish nothing.
struct NestedActivity {
    hub: Arc<crate::activity::ActivityHub>,
    turn_id: String,
    run_id: Option<uuid::Uuid>,
    call_id: String,
    tool: String,
    via: String,
    done: bool,
}

impl NestedActivity {
    fn started(state: &GatewayState, claims: &DelegationClaims, plan: &CallPlan) -> Option<Self> {
        let hub = state.activity().filter(|h| h.enabled())?.clone();
        let a = NestedActivity {
            hub,
            turn_id: claims.turn_id.clone()?,
            run_id: run_of(claims),
            call_id: format!("gw-{}", uuid::Uuid::new_v4()),
            tool: crate::turn::failure::sanitize_tool_name(&plan.name),
            via: claims.via.clone(),
            done: false,
        };
        let body = EventBody::ToolStarted {
            call_id: a.call_id.clone(),
            call_index: None,
            tool: a.tool.clone(),
            via: Some(a.via.clone()),
            detail: Some(ToolStartedDetail::new(None, &plan.arguments)),
        };
        a.hub.publish(&a.turn_id, a.run_id, body);
        Some(a)
    }

    fn publish_finished(&mut self, ok: bool, code: Option<&str>, refused_by: Option<RefusedBy>, text: &str, filtered: crate::output_rules::Filtered) {
        self.done = true;
        let body = EventBody::ToolFinished {
            call_id: self.call_id.clone(),
            call_index: None,
            tool: self.tool.clone(),
            ok,
            code: code.map(str::to_string),
            refused_by,
            filtered,
            egress_denied: None,
            via: Some(self.via.clone()),
            detail: Some(ToolFinishedDetail::new(text)),
        };
        self.hub.publish(&self.turn_id, self.run_id, body);
    }

    /// One `tool.finished` for every exit after the charge.
    fn finished(mut self, out: &Result<Value, Early>, filtered: crate::output_rules::Filtered) {
        let (ok, code, refused_by, text) = match out {
            Ok(v) if v["isError"] == true => (false, Some(CODE_CALLEE_ERROR), None, result_text(v)),
            Ok(v) => (true, None, None, result_text(v)),
            Err(Early::Result(v)) => (false, Some(CODE_CALLEE_ERROR), None, result_text(v)),
            Err(Early::Tagged { value, code, by }) => (false, Some(*code), *by, result_text(value)),
            // A typed gateway refusal has no result text; only `ApprovalRequired` (the static gate) is an approval refusal.
            Err(Early::Reason(r)) => {
                let by = matches!(r, Reason::ApprovalRequired).then_some(RefusedBy::Approval);
                (false, Some(r.code()), by, String::new())
            }
        };
        self.publish_finished(ok, code, refused_by, &text, filtered);
    }
}

/// A handler future dropped mid-call (the request deadline, a client disconnect) still closes its `tool.started`.
impl Drop for NestedActivity {
    fn drop(&mut self) {
        if !self.done {
            self.publish_finished(false, Some(CODE_CANCELLED), None, "", crate::output_rules::Filtered::None);
        }
    }
}

/// The text blocks of an MCP result, joined.
fn result_text(v: &Value) -> String {
    let blocks = v["content"].as_array().map(Vec::as_slice).unwrap_or_default();
    blocks.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n")
}

/// Step 3: the live `uses`, the qualified name resolved to `<Y>__<raw>`, the reserved-hook check, the manifest and the `allow` list.
async fn plan_call(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    params: &Value,
) -> Result<CallPlan, Reason> {
    let run = run_of(claims);
    // Never wrap a u8: an overflow is a depth refusal, before anything is minted or dialled.
    if claims.depth.checked_add(1).is_none() {
        return Err(refuse(state, principal, &claims.via, "mcp:tools/call", Reason::DepthExceeded, run).await);
    }
    let uses = live_uses(state, principal, &claims.via, "mcp:tools/call", run).await?;
    let name = params
        .get("name")
        .and_then(|n| n.as_str())
        .ok_or(Reason::InvalidRequest("invalid_request_error: params.name must be a string"))?;
    let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let matches = prefix_matches(name, &uses.capabilities);
    if matches.len() > 1 {
        // tools/list hides such collisions; a call must not guess between them either.
        return Err(Reason::InvalidRequest("invalid_request_error: ambiguous tool name"));
    }
    let Some(&(y, raw)) = matches.first() else {
        return Err(unmatched_name(state, claims, principal, name).await);
    };
    let resource = format!("capability:{y}");
    if kubeclaw_store::hook_names::is_reserved_hook_prefix(raw) {
        return Err(refuse(state, principal, &claims.via, &resource, Reason::HookNotCallable, run).await);
    }
    let cap = registry::get_capability(&state.pool, y).await.map_err(|e| {
        tracing::error!(error = ?e, "gateway manifest read failed");
        Reason::Internal
    })?;
    let Some(cap) = cap else {
        return Err(refuse(state, principal, &claims.via, &resource, Reason::TargetUnknown, run).await);
    };
    // docs/specs/2026-11-09-v2-capability-tools.md section 7: a tool outside the capability's `allow` is refused before the approval
    // gate, the quota and any dial. Exact, case-sensitive match on the raw tool name.
    if let Some(allow) = cap.tools.as_ref().and_then(|p| p.allow.as_ref()) {
        if !allow.iter().any(|a| a == raw) {
            return Err(refuse(state, principal, &claims.via, &resource, Reason::ToolNotAllowed, run).await);
        }
    }
    Ok(CallPlan { name: name.to_string(), y: y.to_string(), raw: raw.to_string(), cap, resource, arguments, filtered: crate::output_rules::Filtered::None })
}

/// A name no DECLARED capability matches: a registered capability the caller did NOT declare is an audited `not_declared`; a name
/// matching no registered capability stays a plain 400.
async fn unmatched_name(state: &GatewayState, claims: &DelegationClaims, principal: PrincipalId, name: &str) -> Reason {
    let registered = match registry::longest_registered_capability(&state.pool, &undeclared_candidates(name)).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = ?e, "gateway manifest read failed");
            return Reason::Internal;
        }
    };
    match registered {
        Some(other) => {
            refuse(state, principal, &claims.via, &format!("capability:{other}"), Reason::NotDeclared, run_of(claims)).await
        }
        None => Reason::InvalidRequest("invalid_request_error: unknown tool name"),
    }
}

/// An `isError` exit of the check phase: audited under `reason` (an `authz_audit` deny row, like `refuse` writes) and answered with the fixed `text`. If the audit row cannot be written the call still fails closed, as `Internal`.
pub(super) async fn tool_exit(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    plan: &CallPlan,
    reason: &'static str,
    text: &str,
) -> Early {
    let written = super::write_refusal_row(state, principal, &claims.via, &plan.resource, reason, run_of(claims)).await;
    if let Err(e) = written {
        tracing::error!(error = ?e, reason, "writing a gateway tool refusal audit row failed; failing closed");
        return Early::Reason(Reason::Internal);
    }
    Early::Tagged { value: is_error_result(text), code: reason, by: None }
}

/// Step 7, first half: the call's tool as the callee's listing shows it (`listing::resolve_listed_tool`).
async fn listed_tool(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    plan: &CallPlan,
) -> Result<ListedTool, Early> {
    let failure = match resolve_listed_tool(state, claims, principal, &plan.y, &plan.cap, &plan.raw).await {
        Ok(tool) => return Ok(tool),
        Err(f) => f,
    };
    Err(match failure {
        ResolveFailure::Unknown => tool_exit(state, claims, principal, plan, "tool_unknown", TEXT_UNKNOWN_TOOL).await,
        ResolveFailure::Unverified => {
            tool_exit(state, claims, principal, plan, "tool_unverified", TEXT_TOOL_UNVERIFIED).await
        }
        // A pinned tool keeps its refusal: a pin binds what the server says now.
        ResolveFailure::PinUnverified => {
            refuse(state, principal, &claims.via, &plan.resource, Reason::ToolPinUnverified, run_of(claims)).await.into()
        }
        ResolveFailure::Internal => Reason::Internal.into(),
    })
}

/// Step 7, second half (and step 9 after a rewrite): the arguments against the listed tool's input schema. A schema that does not
/// compile cannot validate and lets the call through (`ToolArgsCheck`'s fail-open).
async fn check_arguments(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    plan: &CallPlan,
    tool: &McpTool,
    check: &crate::turn::tools::ToolArgsCheck,
) -> Result<(), Early> {
    let site = crate::schema_guard::SchemaSite { kind: crate::schema_guard::SchemaKind::Input, capability: &plan.y, tool: &plan.raw };
    match check.check(&plan.name, &site, &tool.input_schema, &plan.arguments) {
        Ok(()) => Ok(()),
        Err(message) => Err(tool_exit(state, claims, principal, plan, "invalid_arguments", &message).await),
    }
}

/// Step 9: the argument guards. Returns the guard's name when it rewrote the call (`plan.arguments` then holds the new arguments).
/// docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.7: an end user is behind a turn or task delegation, so the argument guards see the
/// call (authorization and the `tool_invocation` quota have already passed). A service-mode call is a capability acting as itself (C8):
/// guarded as `svc:<capability>` with no channel, unless `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` restores the old skip.
async fn guard_phase(
    state: &GatewayState,
    headers: &HeaderMap,
    claims: &DelegationClaims,
    principal: PrincipalId,
    plan: &mut CallPlan,
    can_prompt: bool,
) -> Result<(Option<String>, Vec<hooks::AskedGuard>), Early> {
    match guards_apply(state, claims) {
        Ok(true) => {}
        Ok(false) => return Ok((None, Vec::new())),
        // The audit identity is `service:<capability>`: a service `via` that is not a capability has none, so never audit with "".
        Err(reason) => return Err(refuse(state, principal, &claims.via, "mcp:tools/call", reason, run_of(claims)).await.into()),
    }
    let outcome = match run_mcp_guards(state, headers, claims, principal, &plan.name, &plan.y, &plan.raw, &plan.arguments).await {
        Ok(o) => o,
        Err(e) => {
            tracing::error!(error = ?e, capability = ?plan.y, "gateway on_tool_call guard phase failed");
            return Err(Reason::Internal.into());
        }
    };
    let mut guard_note = None;
    match outcome.verdict {
        ToolCallVerdict::Pass => {}
        ToolCallVerdict::Rewritten { arguments: new, by } => {
            plan.arguments = new;
            guard_note = Some(by);
        }
        ToolCallVerdict::Refused(text) => {
            return Err(Early::Tagged { value: is_error_result(&text), code: CODE_GUARD_REFUSED, by: Some(RefusedBy::Guard) })
        }
    }
    // A guard asked for the user's approval and no human is present: refuse, audited like the static gate. The guard's own
    // `call_asked` row was written by the guard runner. If the audit row cannot be written the refusal still stands.
    if can_prompt {
        return Ok((guard_note, outcome.asked_by));
    }
    if let Some(first) = outcome.asked_by.first() {
        let tool = format!("{}__{}", plan.y, plan.raw);
        if let Err(e) = kubeclaw_store::audit::insert_approval_audit(
            &state.pool,
            principal.0,
            &tool,
            "workload_call",
            Some(gateway_guard_ids(claims).audit_id.as_str()),
            &claims.via,
            // D15: a gateway call has no model, so no rationale.
            None,
            run_of(claims),
        )
        .await
        {
            tracing::error!(error = ?e, "writing the approval refusal audit row failed; refusing anyway");
        }
        let value = is_error_result(&workload_ask_refusal(&first.capability));
        return Err(Early::Tagged { value, code: CODE_APPROVAL_REQUIRED, by: Some(RefusedBy::Approval) });
    }
    Ok((guard_note, Vec::new()))
}

/// The callee's identity token and child delegation for a call (empty and `None` for an upstream callee, which is sent neither).
async fn callee_credentials(
    state: &GatewayState,
    claims: &DelegationClaims,
    headers: &HeaderMap,
    principal: PrincipalId,
    plan: &CallPlan,
    upstream: bool,
) -> Result<(String, Option<String>), Early> {
    let (y, run) = (plan.y.as_str(), run_of(claims));
    // The callee-identity mint is what refuses a no-longer-active principal (`ClaimsMintError::PrincipalUnavailable` ->
    // `Reason::PrincipalDisabled`). An upstream call mints none, so make the same audited refusal explicitly.
    if upstream {
        match kubeclaw_store::task::principal_is_active(&state.pool, principal).await {
            Ok(true) => {}
            Ok(false) => return Err(refuse(state, principal, &claims.via, &plan.resource, Reason::PrincipalDisabled, run).await.into()),
            Err(e) => {
                tracing::error!(error = ?e, capability = ?y, "reading the principal state failed (fail closed)");
                return Err(Reason::Internal.into());
            }
        }
        return Ok((String::new(), None));
    }
    let identity = match callee_identity(state, claims, y, plan.cap.identity_claims.as_ref()).await {
        Ok(token) => token,
        // Spec §3.4: this one call fails with the code; nothing is dialled.
        Err(ClaimsMintError::TooLarge(_)) => return Err(Early::Result(is_error_result(kubeclaw_broker::IDENTITY_CLAIMS_TOO_LARGE))),
        Err(e) => {
            let reason = mint_failure_reason(&e);
            if reason == Reason::PrincipalDisabled {
                return Err(refuse(state, principal, &claims.via, &plan.resource, reason, run).await.into());
            }
            tracing::error!(error = %e, capability = ?y, "minting the callee identity failed (fail closed)");
            return Err(reason.into());
        }
    };
    if plan.cap.uses.is_empty() {
        return Ok((identity, None));
    }
    let child_depth = claims.depth.checked_add(1).ok_or(Reason::DepthExceeded)?;
    let parent = extract_token(headers).unwrap_or_default();
    match mint_child(state, claims, y, child_depth, &parent, claims.guard_hops) {
        Ok(t) => Ok((identity, Some(t))),
        Err(e) => {
            // The turn loop's per-call posture: a result the caller can recover from.
            tracing::error!(error = ?e, capability = ?y, "minting a child delegation failed");
            if crate::turn::scope_mint_oversize(&e) {
                crate::target_scope_metrics::record_scoped_refusal(crate::target_scope_metrics::ScopedRefusal::MintOversize);
                return Err(Early::Result(is_error_result(crate::turn::SCOPE_MINT_REFUSAL)));
            }
            Err(Early::Result(is_error_result("capability call failed: delegation unavailable")))
        }
    }
}

/// How long the dial may take: `min(tool_timeout, remaining - 1 s)` of the request deadline (`tool_timeout` is the call's effective
/// timeout, the client default unless the tool declares another one). The guards (step 9) run after the
/// charge (step 8), so the 2 s floor is checked here, after the charge too: less left than that ends the call without a dial as a clean
/// `isError` (`CODE_DEADLINE`) with the quota unit and nested budget it was charged staying spent. Outside a request deadline (`None`)
/// the dial keeps `tool_timeout`.
async fn dial_timeout(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    plan: &CallPlan,
    tool_timeout: Duration,
) -> Result<Duration, Early> {
    match bounded_dial(tool_timeout, deadline_remaining()) {
        Some(t) => Ok(t),
        None => Err(tool_exit(state, claims, principal, plan, CODE_DEADLINE, TEXT_DEADLINE).await),
    }
}

/// The dial time for a call allowed `tool_timeout` with `remaining` of the request deadline left; `None` when less than `DIAL_FLOOR` is left.
fn bounded_dial(tool_timeout: Duration, remaining: Option<Duration>) -> Option<Duration> {
    let Some(remaining) = remaining else {
        return Some(tool_timeout);
    };
    (remaining >= DIAL_FLOOR).then(|| tool_timeout.min(remaining - Duration::from_secs(1)))
}

/// How long this nested `tools/call` may take and whether that is longer than the client's default. The request deadline is not
/// consulted (`left` is `None`): an extended call stretches it (`stretch_deadline`) and `dial_timeout` bounds the dial by what is
/// left afterwards (docs/specs/2026-12-24-v2-long-running-tools.md LT9).
fn nested_call_timeout(state: &GatewayState, plan: &CallPlan) -> (Duration, Duration) {
    let default = state.capabilities.default_call_timeout();
    let declared = plan.cap.tool_timeouts.get(plan.raw.as_str()).map(|s| Duration::from_secs(u64::from(*s)));
    (crate::capability::effective_call_timeout(declared, state.capability_tool_timeout_max, default, None), default)
}

/// What `dial_call` hands back: the result for the caller and whether it is the callee's own answer. Only a callee answer is shown to
/// the `on_tool_result` guards; a result the gateway made (`capability call failed`, the structured-content mismatch) never is.
pub(super) struct Dialled {
    pub(super) value: Value,
    pub(super) callee_answered: bool,
}

/// The dial's outcome before the nested rules: `Ok` for an answer, as MCP JSON after the structured check (`callee_answered` false
/// for a mismatch, whose fixed error the gateway made), `Err` with the fixed `capability call failed` for a failed dial.
fn dial_answer(y: &str, raw: &str, called: anyhow::Result<crate::capability::CallResult>, listed: &ListedTool) -> Result<Dialled, Value> {
    match called {
        Ok(r) => {
            // C5 policy: the callee's `structuredContent` is forwarded verbatim in every case MCP allows it (no `outputSchema` listed,
            // a schema that does not compile (fail open), an `isError` result). It is dropped ONLY on a validation mismatch, which is
            // the fixed isError (the caller never sees the invalid data) that the metric and the activity event count as a callee error.
            // The isError result already yields callee_error for the metric and the activity event (asserted in tests/gateway_pipeline.rs tools_call_replaces_invalid_structured_content_with_the_fixed_error).
            let (r, mismatch) = match listed.tool.output_schema.as_ref() {
                Some(schema) => structured::finish(y, raw, r, Some(schema), &listed.output_check),
                None => (r, false),
            };
            let mut v = json!({"content": r.content, "isError": r.is_error});
            if let Some(structured) = r.structured_content {
                v["structuredContent"] = structured;
            }
            Ok(Dialled { value: v, callee_answered: !mismatch })
        }
        Err(e) => {
            tracing::warn!(error = ?e, capability = ?y, "gateway tools/call: the callee failed");
            Err(is_error_result("capability call failed"))
        }
    }
}

/// Step 11: dials the callee with a FRESH identity token and, iff it declares `uses`, a child delegation.
async fn dial_call(
    state: &GatewayState,
    claims: &DelegationClaims,
    headers: &HeaderMap,
    principal: PrincipalId,
    plan: &mut CallPlan,
    guard_note: Option<String>,
    listed: &ListedTool,
) -> Result<Dialled, Early> {
    let arguments = std::mem::take(&mut plan.arguments);
    let y = plan.y.as_str();
    let target = match state.capabilities.target_for(&plan.cap.endpoint, plan.cap.upstream.as_ref()) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = ?e, capability = ?y, "gateway tools/call: the transport could not be resolved");
            return Ok(Dialled { value: is_error_result("capability call failed"), callee_answered: false });
        }
    };
    let upstream = target.is_broker();
    let (identity, delegation) = callee_credentials(state, claims, headers, principal, plan, upstream).await?;
    // Only the delegation's own turn id is forwarded; the caller's `_meta` never is; an upstream callee gets no context at all.
    let mut call = if upstream { CallContext::default() } else { CallContext { turn_id: claims.turn_id.clone(), ..Default::default() } };
    // An extended call first lengthens the request deadline by what it needs beyond the default; the stretch is held to the end of the dial.
    let (effective, default) = nested_call_timeout(state, plan);
    let extended = effective > default;
    let _stretch = extended.then(|| stretch_deadline(effective - default));
    // The client's own per-request timeout must not cut the call before `within` does.
    call.call_timeout = Some(effective);
    // C10 D5: the guards are done and the time they took is counted; what is left of the request deadline bounds the dial.
    let timeout = dial_timeout(state, claims, principal, plan, effective).await?;
    let epoch = state.health.epoch(y);
    let raw = plan.raw.as_str();
    // Direct keeps today's `call_tool` call EXACTLY (it drops `_meta`) under the per-call timeout; only a broker target uses the new surface.
    let dial = async {
        match &target {
            McpTarget::Direct { endpoint } => {
                state.capabilities.call_tool_with_timeout(endpoint, &identity, raw, arguments, delegation.as_deref(), &call, timeout).await
            }
            McpTarget::Broker { .. } => {
                crate::capability::within(
                    timeout,
                    state.capabilities.call_tool_at(&target, &identity, raw, arguments, None, None, &call),
                )
                .await
                .map(|o| o.result)
            }
        }
    };
    // Step 11: the dial runs under the cancel watch; its end drops the call (MCP `notifications/cancelled`), no health outcome.
    let Some(called) = dial_until_end(state, claims, dial).await else {
        return Err(tool_exit(state, claims, principal, plan, CODE_CANCELLED, TEXT_CALL_CANCELLED).await);
    };
    state.health.record_outcome(y, epoch, Source::Call, &called); // spec 9.1 site 5
    // A dial that ran out of time after the charge is a clean isError (not a 504); the health observation above counts it as a failure.
    if called.as_ref().err().and_then(crate::capability::classify).is_some_and(|(class, _)| class == ErrorClass::Timeout) {
        let in_call = called.as_ref().err().is_some_and(crate::capability::timed_out_in_call);
        crate::capability::metrics::record_call_timeout(y, extended && in_call);
        return Err(tool_exit(state, claims, principal, plan, CODE_CALL_TIMED_OUT, TEXT_CALL_TIMED_OUT).await);
    }
    let mut dialled = match dial_answer(y, raw, called, listed) {
        Ok(d) => d,
        Err(failed) => return Ok(Dialled { value: failed, callee_answered: false }),
    };
    // Step 13: the nested output rules, after the structured validation and before the caller (or a result guard) sees anything.
    let (filtered_v, filtered) = super::nested_rules::filter_nested(state, claims, principal, &plan.name, dialled.value).await;
    dialled.value = filtered_v;
    plan.filtered = filtered;
    if let Some(by) = &guard_note {
        hooks::prepend_modified_note(&mut dialled.value, by);
    }
    Ok(dialled)
}

/// Resolves once the turn or task a delegation belongs to has ended. Built by [`end_signal`]; `Unpin`, so it can be polled by
/// `select!` and `poll!` and owned by a response stream.
pub(super) type EndSignal = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// The end signal of the turn or task `claims` belong to (the one definition behind `/mcp` calls and LLM proxy calls):
/// - Turn mode (agent runs too): the live turn's end watch. A turn that is not live (`subscribe_end` is `None`) has already ended,
///   so the signal is ready at once.
/// - Task mode: one `running_task` query per `task_poll_interval`, the first one period in (admission just checked the row; stream
///   chunks never trigger a query). A database error is logged and read as "still running", so a transient failure cannot cancel a
///   live call. Claims without a valid task id are read as ended.
/// - Service mode: never resolves.
pub(super) fn end_signal(state: &GatewayState, claims: &DelegationClaims) -> EndSignal {
    match claims.mode {
        DelegationMode::Turn => match state.live_turns.subscribe_end(claims.turn_id.as_deref().unwrap_or_default()) {
            // the sender is only ever dropped, so `changed()` resolves (with an error) exactly when the turn ends
            Some(mut end) => Box::pin(async move {
                let _ = end.changed().await;
            }),
            None => Box::pin(std::future::ready(())),
        },
        DelegationMode::Task => {
            let Some(task_id) = task_id_of(claims) else {
                tracing::warn!("gateway: task-mode claims without a valid task id; read as ended");
                return Box::pin(std::future::ready(()));
            };
            let (pool, period) = (state.pool.clone(), state.task_poll_interval);
            Box::pin(async move {
                let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    match kubeclaw_store::task::running_task(&pool, task_id).await {
                        Ok(None) => return,
                        Ok(Some(_)) => {}
                        Err(e) => tracing::warn!(error = ?e, "gateway task liveness poll failed; treating the task as still running"),
                    }
                }
            })
        }
        _ => Box::pin(std::future::pending()),
    }
}

/// Runs `work` until it finishes or `end` resolves; `None` means it ended first and `work` was dropped. An end that is already
/// signalled wins before `work` is first polled (an ended turn is not dialled at all); after that a result that is already complete
/// is delivered, not discarded, so the caller learns the truth about its side effect.
pub(super) async fn until_end<F: std::future::Future<Output = T>, T>(end: &mut EndSignal, work: F) -> Option<T> {
    if futures::poll!(&mut *end).is_ready() {
        return None;
    }
    tokio::select! {
        biased;
        out = work => Some(out),
        () = end => None,
    }
}

/// Runs `dial` until it finishes or the turn or task it belongs to ends; `None` means it ended first and `dial` was dropped (which
/// sends the callee MCP `notifications/cancelled`). See [`end_signal`] for what each mode watches: task mode sees the end up to one
/// poll interval (5 s) late, and checks the row once up front so a task that ended during the listing or the guards is not dialled.
pub(super) async fn dial_until_end<F: std::future::Future<Output = T>, T>(state: &GatewayState, claims: &DelegationClaims, dial: F) -> Option<T> {
    if let (DelegationMode::Task, Some(task_id)) = (&claims.mode, task_id_of(claims)) {
        if matches!(kubeclaw_store::task::running_task(&state.pool, task_id).await, Ok(None)) {
            return None;
        }
    }
    let mut end = end_signal(state, claims);
    until_end(&mut end, dial).await
}

/// The refusal for a callee-identity mint that did not produce a token (`TooLarge` is handled
/// before this): a principal that is no longer active is the audited `PrincipalDisabled`
/// refusal, anything else fails closed as `Internal`.
fn mint_failure_reason(e: &ClaimsMintError) -> Reason {
    match e {
        ClaimsMintError::PrincipalUnavailable => Reason::PrincipalDisabled,
        _ => Reason::Internal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_broker::{DelegationMode, KeyRing};

    #[test]
    fn delivered_filtered_is_the_text_the_caller_gets() {
        use crate::output_rules::Filtered::{self, Redacted, Withheld};
        use GuardKind::{None as NoGuard, Passed, Replaced, Withheld as GuardWithheld};
        let none = Filtered::None;
        // (first pass, guard, second pass, delivered text is marked)
        let table = [
            (none, NoGuard, none, false),
            (none, NoGuard, Redacted, false),
            (none, NoGuard, Withheld, false),
            (none, Passed, none, false),
            (none, Passed, Redacted, false),
            (none, Passed, Withheld, false),
            (none, Replaced, none, false),
            (none, Replaced, Redacted, true),
            (none, Replaced, Withheld, true),
            (none, GuardWithheld, none, false),
            (none, GuardWithheld, Redacted, false),
            (none, GuardWithheld, Withheld, false),
            (Redacted, NoGuard, none, true),
            (Redacted, NoGuard, Redacted, true),
            (Redacted, NoGuard, Withheld, true),
            (Redacted, Passed, none, true),
            (Redacted, Passed, Redacted, true),
            (Redacted, Passed, Withheld, true),
            (Redacted, Replaced, none, false),
            (Redacted, Replaced, Redacted, true),
            (Redacted, Replaced, Withheld, true),
            (Redacted, GuardWithheld, none, false),
            (Redacted, GuardWithheld, Redacted, false),
            (Redacted, GuardWithheld, Withheld, false),
            (Withheld, NoGuard, none, true),
            (Withheld, NoGuard, Redacted, true),
            (Withheld, NoGuard, Withheld, true),
            (Withheld, Passed, none, true),
            (Withheld, Passed, Redacted, true),
            (Withheld, Passed, Withheld, true),
            (Withheld, Replaced, none, true),
            (Withheld, Replaced, Redacted, true),
            (Withheld, Replaced, Withheld, true),
            (Withheld, GuardWithheld, none, true),
            (Withheld, GuardWithheld, Redacted, true),
            (Withheld, GuardWithheld, Withheld, true),
        ];
        for (first, guard, second, want) in table {
            assert_eq!(delivered_filtered(first, guard, second), want, "{first:?} {guard:?} {second:?}");
        }
        assert!(!delivered_filtered(Redacted, GuardKind::Replaced, Filtered::None), "a clean replacement is not marked");
        assert!(!delivered_filtered(Redacted, GuardKind::Withheld, Filtered::None), "a guard's own text is not marked");
        assert!(delivered_filtered(Withheld, GuardKind::Withheld, Filtered::None), "a rule withhold stays marked");
    }

    fn caps(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_workload_ask_refusal_names_the_guard() {
        assert_eq!(
            workload_ask_refusal("ga"),
            "tool call refused: guard ga requires user approval, which a workload cannot give"
        );
    }

    #[test]
    fn longest_prefix_wins_and_the_remainder_is_passed_verbatim() {
        let c = caps(&["a", "a__b", "echo"]);
        assert_eq!(resolve_tool_name("a__b__c", &c), Some(("a__b", "c")));
        assert_eq!(resolve_tool_name("a__x", &c), Some(("a", "x")));
        assert_eq!(
            resolve_tool_name("echo__kubeclaw/on_turn_pre", &c),
            Some(("echo", "kubeclaw/on_turn_pre"))
        );
        assert_eq!(resolve_tool_name("echo__", &c), None);
        assert_eq!(resolve_tool_name("other__x", &c), None);
        assert_eq!(resolve_tool_name("echo", &c), None);
        assert_eq!(resolve_tool_name("ech__o", &c), None);
    }

    #[test]
    fn token_exp_reads_the_exp_claim_of_a_jwt_payload() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        let payload = URL_SAFE_NO_PAD.encode(br#"{"exp":1234567890,"x":1}"#);
        assert_eq!(token_exp(&format!("h.{payload}.s")), Some(1234567890));
        assert_eq!(token_exp("not-a-jwt"), None);
        assert_eq!(token_exp("h.!!!.s"), None);
    }

    #[test]
    fn a_principal_unavailable_mint_maps_to_the_audited_principal_disabled_refusal() {
        // `authorize()` rejects a disabled principal first, so this arm is unreachable end to
        // end; the mapping is pinned directly.
        assert_eq!(
            mint_failure_reason(&ClaimsMintError::PrincipalUnavailable),
            Reason::PrincipalDisabled
        );
        assert_eq!(
            mint_failure_reason(&ClaimsMintError::Internal(anyhow::anyhow!("x"))),
            Reason::Internal,
            "control: other failures stay Internal"
        );
    }

    fn state() -> GatewayState {
        // The pool is never touched by `mint_child`.
        let pool = sqlx::PgPool::connect_lazy("postgres://x:x@127.0.0.1:1/x").unwrap();
        GatewayState::try_new(
            pool.clone(),
            Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool)),
            Some(KeyRing::generate("k1")),
            Arc::new(crate::turn::live::LiveTurns::default()),
            super::super::GatewayConfig::from_lookup(|_| None).unwrap(),
            "http://b",
        )
        .unwrap()
    }

    fn parent_claims() -> DelegationClaims {
        DelegationClaims { tree: None, cid: None,
            agent_run: None,
            guard_hops: None,
            sub: uuid::Uuid::new_v4().to_string(),
            via: "capability:a".into(),
            mode: DelegationMode::Service,
            turn_id: None,
            channel_instance: None,
            conversation_ref: None,
            depth: 1,
            epoch: Some(0),
            task_id: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        }
    }

    #[test]
    fn dial_timeout_uses_the_tool_timeout_and_the_stretched_deadline() {
        let s = Duration::from_secs;
        assert_eq!(bounded_dial(s(120), Some(s(133))), Some(s(120)), "the default tool timeout under the base deadline: the old value");
        assert_eq!(bounded_dial(s(250), Some(s(130) + s(133))), Some(s(250)), "an extended call after its stretch");
        assert_eq!(bounded_dial(s(250), Some(s(10))), Some(s(9)), "the deadline bounds the dial");
        assert_eq!(bounded_dial(s(120), Some(s(2))), Some(s(1)), "at the floor");
        assert_eq!(bounded_dial(s(120), Some(Duration::from_millis(1999))), None, "below the floor: no dial");
        assert_eq!(bounded_dial(s(250), None), Some(s(250)), "outside a request deadline");
    }

    #[test]
    fn deadline_remaining_is_none_outside_a_run() {
        assert_eq!(deadline_remaining(), None);
    }

    #[test]
    fn result_stretch_is_twice_the_longest_budget_and_none_for_zero() {
        assert_eq!(result_stretch(Duration::ZERO), None, "no result guard: no stretch");
        assert_eq!(result_stretch(Duration::from_secs(3)), Some(Duration::from_secs(6)));
        assert_eq!(result_stretch(Duration::from_millis(1500)), Some(Duration::from_secs(3)));
        assert_eq!(result_stretch(Duration::MAX), Some(Duration::MAX), "saturates, never panics");
    }

    /// The result stretch holds the request deadline open while the future holding it lives, and a drop mid-await (a cancel) refunds
    /// what it did not use: the deadline afterwards is where it was, give or take the time the dropped future ran.
    #[tokio::test]
    async fn the_result_stretch_holds_the_deadline_and_refunds_it_on_drop() {
        let stretch = Arc::new(Stretch::default());
        stretch.set_base(tokio::time::Instant::now() + Duration::from_secs(10));
        DEADLINE_STRETCH
            .scope(stretch, async {
                let before = deadline_remaining().expect("inside a request");
                let held = async {
                    let _stretch = result_stretch(Duration::from_secs(5)).map(stretch_deadline);
                    let during = deadline_remaining().expect("inside a request");
                    assert!(during > before + Duration::from_secs(9), "held open by twice the budget: {during:?} vs {before:?}");
                    std::future::pending::<()>().await
                };
                assert!(tokio::time::timeout(Duration::from_millis(50), held).await.is_err(), "dropped mid-await");
                let after = deadline_remaining().expect("inside a request");
                assert!(after < before + Duration::from_secs(1), "refunded: {after:?} vs {before:?}");
                assert!(after + Duration::from_secs(1) > before, "only the time used is kept: {after:?} vs {before:?}");
            })
            .await;
    }

    #[tokio::test]
    async fn callee_identity_for_a_disabled_principal_is_principal_unavailable() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        kubeclaw_test_support::fixtures::insert_channel(&pool, "chan", "oidc_jwt").await;
        let off =
            kubeclaw_test_support::fixtures::insert_user(&pool, "off", None, "disabled").await;
        let on = kubeclaw_test_support::fixtures::insert_user(&pool, "on", None, "active").await;
        let st = db_state(pool);
        let decl: IdentityClaimsDecl =
            serde_json::from_value(serde_json::json!({"username": true})).unwrap();
        assert!(matches!(
            callee_identity(&st, &turn_claims(off, Some("chan")), "rag", Some(&decl)).await,
            Err(ClaimsMintError::PrincipalUnavailable)
        ));
        assert!(
            callee_identity(&st, &turn_claims(on, Some("chan")), "rag", Some(&decl))
                .await
                .is_ok(),
            "positive control"
        );
    }

    /// A turn-mode delegation with no channel instance can't be minted (shape rules), but the
    /// mapping must not rely on that: it fails closed, never as service mode (no D4 suppression).
    #[tokio::test]
    async fn callee_identity_fails_closed_for_a_turn_delegation_without_a_channel() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        kubeclaw_test_support::fixtures::insert_channel(&pool, "chan", "oidc_jwt").await;
        let on = kubeclaw_test_support::fixtures::insert_user(&pool, "on", None, "active").await;
        let st = db_state(pool);
        let decl: IdentityClaimsDecl =
            serde_json::from_value(serde_json::json!({"username": true})).unwrap();
        for bad in [None, Some("")] {
            assert!(
                matches!(
                    callee_identity(&st, &turn_claims(on, bad), "rag", Some(&decl)).await,
                    Err(ClaimsMintError::Internal(_))
                ),
                "channel_instance {bad:?}"
            );
        }
        assert!(
            callee_identity(&st, &turn_claims(on, Some("chan")), "rag", Some(&decl))
                .await
                .is_ok(),
            "positive control"
        );
    }

    fn db_state(pool: sqlx::PgPool) -> GatewayState {
        GatewayState::try_new(
            pool.clone(),
            Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool)),
            Some(KeyRing::generate("k1")),
            Arc::new(crate::turn::live::LiveTurns::default()),
            super::super::GatewayConfig::from_lookup(|_| None).unwrap(),
            "http://b",
        )
        .unwrap()
    }

    fn turn_claims(p: uuid::Uuid, channel: Option<&str>) -> DelegationClaims {
        DelegationClaims { tree: None, cid: Some(DelegationClaims::test_turn_cid()),
            agent_run: None,
            guard_hops: None,
            sub: p.to_string(),
            via: "capability:a".into(),
            mode: DelegationMode::Turn,
            turn_id: Some("t".into()),
            channel_instance: channel.map(Into::into),
            conversation_ref: Some("conv".into()),
            depth: 1,
            epoch: None,
            task_id: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        }
    }

    #[tokio::test]
    async fn mint_child_lives_exactly_as_long_as_the_parent_and_fails_on_a_dead_parent() {
        let st = state();
        let c = parent_claims();
        let parent = st
            .keyring
            .mint_delegation(&c, Duration::from_secs(90))
            .unwrap();
        let child = mint_child(&st, &c, "b", 2, &parent, c.guard_hops).unwrap();
        assert_eq!(token_exp(&child), token_exp(&parent), "exp is identical");
        let v = st.keyring.verify_delegation(&child).unwrap();
        assert_eq!(
            (v.via.as_str(), v.depth, v.sub),
            ("capability:b", 2, c.sub.clone())
        );
        // Negative controls: unusable / already-expired parents mint nothing.
        assert!(mint_child(&st, &c, "b", 2, "garbage", None).is_err());
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        let past = format!("h.{}.s", URL_SAFE_NO_PAD.encode(br#"{"exp":1}"#));
        assert!(mint_child(&st, &c, "b", 2, &past, None).is_err());
    }

    #[tokio::test]
    async fn mint_child_copies_the_cid() {
        let st = state();
        let cid = uuid::Uuid::new_v4().to_string();
        let turn_parent = DelegationClaims { cid: Some(cid.clone()), ..turn_claims(uuid::Uuid::new_v4(), Some("c")) };
        let parent = st.keyring.mint_delegation(&turn_parent, Duration::from_secs(90)).unwrap();
        let child = mint_child(&st, &turn_parent, "b", 2, &parent, None).unwrap();
        let v = st.keyring.verify_delegation(&child).unwrap();
        assert_eq!(v.cid.as_deref(), Some(cid.as_str()), "the child carries the parent's call id");
        let grandchild = mint_child(&st, &v, "c", 3, &child, None).unwrap();
        assert_eq!(st.keyring.verify_delegation(&grandchild).unwrap().cid.as_deref(), Some(cid.as_str()));
        // A service-mode parent has none, and so does its child.
        let svc = parent_claims();
        let sp = st.keyring.mint_delegation(&svc, Duration::from_secs(90)).unwrap();
        let sc = mint_child(&st, &svc, "b", 2, &sp, None).unwrap();
        assert_eq!(st.keyring.verify_delegation(&sc).unwrap().cid, None);
    }

    #[tokio::test]
    async fn mint_child_inherits_the_parents_scope() {
        use kubeclaw_broker::{ScopeClaim, TargetScope};
        let st = state();
        let scope = TargetScope::parse(&serde_json::json!({"targets": [{"host": "api.example.com"}]})).unwrap();
        let root = uuid::Uuid::new_v4();
        let scoped = ScopeClaim::Scoped { root, scope: std::sync::Arc::new(scope.clone()) };
        let scoped_parent = DelegationClaims { scope: scoped.clone(), ..turn_claims(uuid::Uuid::new_v4(), Some("c")) };
        let parent = st.keyring.mint_delegation(&scoped_parent, Duration::from_secs(90)).unwrap();
        let child = mint_child(&st, &scoped_parent, "b", 2, &parent, None).unwrap();
        let v = st.keyring.verify_delegation(&child).unwrap();
        assert_eq!(v.scope, scoped, "the child carries the parent's root and targets");
        // A scoped lineage never turns unscoped through a second hop.
        let grandchild = mint_child(&st, &v, "c", 3, &child, None).unwrap();
        assert_eq!(st.keyring.verify_delegation(&grandchild).unwrap().scope, scoped);
        // An unscoped (service) parent stays unscoped.
        let unscoped = parent_claims();
        let up = st.keyring.mint_delegation(&unscoped, Duration::from_secs(90)).unwrap();
        let uc = mint_child(&st, &unscoped, "b", 2, &up, None).unwrap();
        assert_eq!(st.keyring.verify_delegation(&uc).unwrap().scope, ScopeClaim::Unscoped);
    }

    #[tokio::test]
    async fn mint_child_copies_tree_and_a_grandchild_keeps_it() {
        let st = state();
        let tree = uuid::Uuid::new_v4().to_string();
        let parent = DelegationClaims { tree: Some(tree.clone()), ..turn_claims(uuid::Uuid::new_v4(), Some("c")) };
        let pt = st.keyring.mint_delegation(&parent, Duration::from_secs(90)).unwrap();
        let child = mint_child(&st, &parent, "b", 2, &pt, None).unwrap();
        let cc = st.keyring.verify_delegation(&child).unwrap();
        assert_eq!(cc.tree, Some(tree.clone()));
        let grandchild = mint_child(&st, &cc, "c", 3, &child, None).unwrap();
        assert_eq!(st.keyring.verify_delegation(&grandchild).unwrap().tree, Some(tree));
        // No tree in, none out.
        let plain = turn_claims(uuid::Uuid::new_v4(), Some("c"));
        let tok = st.keyring.mint_delegation(&plain, Duration::from_secs(90)).unwrap();
        let c = mint_child(&st, &plain, "b", 2, &tok, None).unwrap();
        assert_eq!(st.keyring.verify_delegation(&c).unwrap().tree, None);
    }

    #[test]
    fn gateway_guard_ids_name_the_audit_row_and_the_callers_own_guard() {
        let turn = DelegationClaims { tree: None, cid: Some(DelegationClaims::test_turn_cid()),
            agent_run: None,
            guard_hops: None,
            sub: "s".into(),
            via: "capability:summarise".into(),
            mode: DelegationMode::Turn,
            turn_id: Some("t1".into()),
            channel_instance: Some("c".into()),
            conversation_ref: Some("r".into()),
            depth: 1,
            epoch: None,
            task_id: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        };
        let ids = gateway_guard_ids(&turn);
        assert_eq!(
            (ids.audit_id.as_str(), ids.audit_via.as_str(), ids.skip_capability.as_deref()),
            ("t1", "gateway:capability:summarise", Some("summarise"))
        );
        let task = DelegationClaims {
            via: "tool:scan".into(),
            mode: DelegationMode::Task,
            turn_id: None,
            task_id: Some("abc".into()),
            epoch: Some(0),
            ..turn
        };
        let ids = gateway_guard_ids(&task);
        assert_eq!(
            (ids.audit_id.as_str(), ids.audit_via.as_str(), ids.skip_capability),
            ("task:abc", "gateway:tool:scan", None),
            "a tool Job caller has no guard capability of its own to skip"
        );
    }

    #[test]
    fn gateway_guard_ids_name_a_service_call_service_capability() {
        let svc = DelegationClaims {
            via: "capability:ingest".into(),
            mode: DelegationMode::Service,
            turn_id: None,
            channel_instance: None,
            conversation_ref: None,
            ..turn_claims(uuid::Uuid::nil(), None)
        };
        let ids = gateway_guard_ids(&svc);
        assert_eq!(
            (ids.audit_id.as_str(), ids.audit_via.as_str(), ids.skip_capability.as_deref()),
            ("service:ingest", "gateway:capability:ingest", Some("ingest"))
        );
        let tool = DelegationClaims { via: "tool:scan".into(), ..svc };
        assert_eq!(gateway_guard_ids(&tool).audit_id, "", "a non-capability service via has no audit id (guard_phase refuses it)");
    }

    fn listed(output_schema: Option<Value>) -> ListedTool {
        let tool = McpTool { name: "t".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema, annotations: None };
        ListedTool { tool, output_check: Arc::new(crate::turn::tools::ToolArgsCheck::default()) }
    }

    #[test]
    fn only_the_dial_ok_branch_is_callee_answered() {
        let answer = |is_error: bool, structured: Option<Value>| {
            Ok(crate::capability::CallResult { content: json!([{"type": "text", "text": "x"}]), is_error, structured_content: structured })
        };
        let d = dial_answer("y", "t", answer(false, Some(json!({"n": 1}))), &listed(None)).unwrap();
        assert!(d.callee_answered);
        assert_eq!(d.value, json!({"content": [{"type": "text", "text": "x"}], "isError": false, "structuredContent": {"n": 1}}));
        assert!(dial_answer("y", "t", answer(true, None), &listed(None)).unwrap().callee_answered, "a callee's own isError answer");
        let schema = Some(json!({"type": "object", "required": ["n"]}));
        let valid = dial_answer("y", "t", answer(false, Some(json!({"n": 1}))), &listed(schema.clone())).unwrap();
        assert!(valid.callee_answered, "a structured answer that matches its schema");
        let mismatch = dial_answer("y", "t", answer(false, Some(json!({}))), &listed(schema)).unwrap();
        assert!(!mismatch.callee_answered, "the mismatch error is the gateway's: {}", mismatch.value);
        assert_eq!(mismatch.value["isError"], true);
        let failed = dial_answer("y", "t", Err(anyhow::anyhow!("down")), &listed(None)).err().expect("a failed dial is no answer");
        assert_eq!(failed, is_error_result("capability call failed"));
    }

    #[test]
    fn a_result_the_first_rule_pass_withheld_stays_withheld_and_the_note_leads_once() {
        use crate::output_rules::{withheld_value, Filtered, Shape};
        let result = || json!({"content": [{"type": "text", "text": "orig"}], "isError": false});
        let withheld = withheld_value(Shape::McpResult);
        for verdict in [
            hooks::ToolResultVerdict::Pass,
            hooks::ToolResultVerdict::Replaced("new".into()),
            hooks::ToolResultVerdict::Withheld("tool result withheld by g".into()),
        ] {
            assert_eq!(guarded_value(withheld.clone(), verdict.clone(), Filtered::Withheld, None), withheld, "{verdict:?}");
        }
        assert_eq!(
            guarded_value(result(), hooks::ToolResultVerdict::Replaced("new".into()), Filtered::Redacted, None),
            json!({"content": [{"type": "text", "text": "new"}], "isError": false}),
            "control: a redacted first pass lets a replacement stand"
        );
        let mut noted = result();
        hooks::prepend_modified_note(&mut noted, "zz");
        let note = json!({"type": "text", "text": "arguments were modified by guard zz"});
        assert_eq!(guarded_value(noted.clone(), hooks::ToolResultVerdict::Pass, Filtered::None, Some("zz")), noted, "once");
        let replaced = guarded_value(noted, hooks::ToolResultVerdict::Replaced("new".into()), Filtered::None, Some("zz"));
        assert_eq!(replaced["content"], json!([note, {"type": "text", "text": "new"}]));
    }

    #[test]
    fn a_nested_guard_is_a_call_or_a_result_hook_in_either_spelling() {
        let h = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for yes in [["kubeclaw.on_tool_call"], ["kubeclaw/on_tool_call"], ["kubeclaw.on_tool_result"], ["kubeclaw/on_tool_result"]] {
            assert!(declares_a_nested_guard(&h(&yes)), "{yes:?}");
        }
        assert!(!declares_a_nested_guard(&h(&["kubeclaw.on_turn_pre", "kubeclaw.on_task_complete"])));
        assert!(!declares_a_nested_guard(&[]));
    }

    #[tokio::test]
    async fn the_guards_apply_to_every_mode_but_a_switched_off_service_call() {
        let turn = turn_claims(uuid::Uuid::nil(), Some("chan"));
        let svc = parent_claims();
        assert_eq!(guards_apply(&state(), &turn), Ok(true));
        assert_eq!(guards_apply(&state(), &DelegationClaims { mode: DelegationMode::Task, ..turn.clone() }), Ok(true));
        assert_eq!(guards_apply(&state(), &svc), Ok(true));
        assert_eq!(guards_apply(&state().with_service_guards(false), &svc), Ok(false));
        assert_eq!(guards_apply(&state().with_service_guards(false), &turn), Ok(true), "the switch is service mode only");
        let tool = DelegationClaims { via: "tool:scan".into(), ..svc };
        assert_eq!(guards_apply(&state(), &tool), Err(Reason::BadToken), "no audit identity: refused, never audited with \"\"");
    }
}
