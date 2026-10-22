//! `POST /mcp` (docs/specs/2026-10-02-v2-capability-composition.md §4.9, §13 C11): a
//! stateless streamable-HTTP MCP server on the gateway listener (no session ids issued
//! or read). `tools/list` shows the intersection (live `uses` ∩ registered ∩
//! `authorize`); `tools/call` invokes the callee through the existing `CapabilityClient`
//! with a FRESH identity token and, iff the callee declares `uses`, a CHILD delegation
//! at depth + 1 whose lifetime is exactly the parent's remaining lifetime.
use super::error::Reason;
use super::wire::{has_duplicate_key_in_request_or_params, read_capped_body};
use super::{
    admit_session, admit_target, authenticate, extract_token, refuse, GatewayState, Target,
};
use crate::capability::health::Source;
use crate::capability::{delegation_ttl, mcp::MCP_PROTOCOL_VERSION, CallContext, McpTool};
use crate::principal_claims::{
    mint_workload_identity, ClaimsContext, ClaimsMintError, WorkloadIdentityRequest,
};
use crate::quota::QuotaKind;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use kubeclaw_store::registry::IdentityClaimsDecl;
use kubeclaw_store::{registry, PrincipalId};
use serde_json::{json, Value};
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
fn token_exp(token: &str) -> Option<i64> {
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
) -> anyhow::Result<String> {
    let exp = token_exp(parent_token)
        .and_then(|e| u64::try_from(e).ok())
        .ok_or_else(|| anyhow::anyhow!("parent token has no usable exp"))?;
    let ttl = (UNIX_EPOCH + Duration::from_secs(exp))
        .duration_since(SystemTime::now())
        .map_err(|_| anyhow::anyhow!("parent token has already expired"))?;
    state.keyring.mint_delegation(
        &DelegationClaims {
            sub: claims.sub.clone(),
            via: format!("capability:{callee}"),
            mode: claims.mode,
            turn_id: claims.turn_id.clone(),
            channel_instance: claims.channel_instance.clone(),
            conversation_ref: claims.conversation_ref.clone(),
            depth: child_depth,
            epoch: claims.epoch,
            task_id: claims.task_id.clone(),
        },
        ttl,
    )
}

fn jsonrpc_result(id: Value, result: Value) -> Response {
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}
fn jsonrpc_error(id: Value, code: i64, message: &str) -> Response {
    Json(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
        .into_response()
}
/// A fixed `isError` result: nothing about the failure leaks to the caller.
fn is_error_result(text: &str) -> Value {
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
    let _permit = state
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| Reason::ConcurrencyCap)?;
    let bytes = read_capped_body(state, &headers, body).await?;
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway /mcp request refused before a verified principal"
        );
    })?;
    let req = parse_request(&bytes)?;
    match tokio::time::timeout(state.mcp_deadline, dispatch(state, claims, &headers, req)).await {
        Ok(r) => r,
        Err(_) => {
            tracing::warn!("gateway /mcp request exceeded its overall deadline");
            Err(Reason::GatewayTimeout)
        }
    }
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
        Some(u) => Ok(u),
        None => Err(refuse(state, principal, via, audit_resource, Reason::ViaUnknown).await),
    }
}

fn identity_for(
    state: &GatewayState,
    claims: &DelegationClaims,
    audience: &str,
) -> Result<String, Reason> {
    // Service mode: both context strings are "" (the identity token has no optional fields, §4.9).
    state
        .keyring
        .mint_identity(
            &claims.sub,
            claims.channel_instance.as_deref().unwrap_or(""),
            claims.conversation_ref.as_deref().unwrap_or(""),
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
    })
    .await
    .map(|minted| minted.token)
}

async fn tools_list(
    state: &Arc<GatewayState>,
    claims: DelegationClaims,
    id: Value,
) -> Result<Response, Reason> {
    let (principal, channel) = admit_session(state, &claims, "mcp:tools/list", false).await?;
    let uses = live_uses(state, principal, &claims.via, "mcp:tools/list").await?;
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
        dials.push((
            y.clone(),
            cap.endpoint,
            identity_for(state, &claims, y)?,
            state.health.epoch(y),
            cap.approval_tools,
        ));
    }
    let listed = futures::future::join_all(
        dials
            .iter()
            .map(|(_, endpoint, identity, _, _)| state.capabilities.list_tools(endpoint, identity)),
    )
    .await;
    for ((y, _, _, epoch, approval_tools), result) in dials.iter().zip(listed) {
        state
            .health
            .record_outcome(y, *epoch, Source::Listing, &result);
        match result {
            Ok(tools) => {
                for item in crate::turn::tools::unmatched_items(approval_tools, &tools) {
                    tracing::warn!(capability = %y, item = %item, "approval_tools item matches no tool in this listing");
                }
                for (qualified, t) in crate::turn::tools::admit_capability_tools(y, tools) {
                    producers.entry(qualified).or_default().push(t);
                }
            }
            // Fail open on enumeration (fail closed per call), as for hooks.
            Err(e) => tracing::warn!(
                error = ?e, capability = ?y,
                "gateway tools/list: a capability was unreachable; skipped"
            ),
        }
    }
    // Two tools qualifying to the same name are BOTH omitted (mirrors the turn loop's collision rule).
    let tools: Vec<Value> = producers
        .into_iter()
        .filter(|(_, v)| v.len() == 1)
        .map(|(name, mut v)| {
            let t = v.remove(0);
            json!({"name": name, "description": t.description, "inputSchema": t.input_schema})
        })
        .collect();
    Ok(jsonrpc_result(id, json!({"tools": tools})))
}

async fn tools_call(
    state: &Arc<GatewayState>,
    claims: DelegationClaims,
    headers: &HeaderMap,
    req: RpcRequest,
) -> Result<Response, Reason> {
    // Steps 4-5; the callee's token will be depth + 1, so depth must be < max_depth.
    let (principal, channel) = admit_session(state, &claims, "mcp:tools/call", true).await?;
    // Never wrap a u8: an overflow is a depth refusal, before anything is minted or dialled.
    let Some(child_depth) = claims.depth.checked_add(1) else {
        return Err(refuse(
            state,
            principal,
            &claims.via,
            "mcp:tools/call",
            Reason::DepthExceeded,
        )
        .await);
    };
    let uses = live_uses(state, principal, &claims.via, "mcp:tools/call").await?;
    let name = req
        .params
        .get("name")
        .and_then(|n| n.as_str())
        .ok_or(Reason::InvalidRequest(
            "invalid_request_error: params.name must be a string",
        ))?;
    let arguments = req
        .params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let matches = prefix_matches(name, &uses.capabilities);
    if matches.len() > 1 {
        // tools/list hides such collisions; a call must not guess between them either.
        return Err(Reason::InvalidRequest(
            "invalid_request_error: ambiguous tool name",
        ));
    }
    let Some(&(y, raw)) = matches.first() else {
        // A registered capability the caller did NOT declare is an audited not_declared;
        // a name matching no registered capability stays a plain 400.
        let registered =
            registry::longest_registered_capability(&state.pool, &undeclared_candidates(name))
                .await
                .map_err(|e| {
                    tracing::error!(error = ?e, "gateway manifest read failed");
                    Reason::Internal
                })?;
        return Err(match registered {
            Some(other) => {
                refuse(
                    state,
                    principal,
                    &claims.via,
                    &format!("capability:{other}"),
                    Reason::NotDeclared,
                )
                .await
            }
            None => Reason::InvalidRequest("invalid_request_error: unknown tool name"),
        });
    };
    let resource = format!("capability:{y}");
    if kubeclaw_store::hook_names::is_reserved_hook_prefix(raw) {
        return Err(refuse(
            state,
            principal,
            &claims.via,
            &resource,
            Reason::HookNotCallable,
        )
        .await);
    }
    let Some(cap) = registry::get_capability(&state.pool, y)
        .await
        .map_err(|e| {
            tracing::error!(error = ?e, "gateway manifest read failed");
            Reason::Internal
        })?
    else {
        return Err(refuse(
            state,
            principal,
            &claims.via,
            &resource,
            Reason::TargetUnknown,
        )
        .await);
    };
    // No human is present on this path: a tool its capability gates behind /approve is refused before quota, minting or a
    // dial. The audit row names the tool; if it cannot be written the refusal still stands (fail closed).
    if kubeclaw_store::registry::approval_list_gates(&cap.approval_tools, raw) {
        if let Err(e) = kubeclaw_store::audit::insert_approval_audit(
            &state.pool,
            principal.0,
            &format!("{y}__{raw}"),
            "workload_call",
            claims.turn_id.as_deref(),
            &claims.via,
        )
        .await
        {
            tracing::error!(error = ?e, capability = ?y, "writing the approval refusal audit row failed; refusing anyway");
        }
        return Err(Reason::ApprovalRequired);
    }
    // Steps 6-9 for target `capability:Y` (`tool_invocation` quota against `sub`).
    admit_target(
        state,
        &claims,
        principal,
        &channel,
        &Target::Capability(y.to_string()),
        Some(QuotaKind::ToolInvocation),
    )
    .await?;

    let identity = match callee_identity(state, &claims, y, cap.identity_claims.as_ref()).await {
        Ok(token) => token,
        Err(ClaimsMintError::TooLarge(_)) => {
            // Spec §3.4: this one call fails with the code; nothing is dialled.
            return Ok(jsonrpc_result(
                req.id,
                is_error_result(kubeclaw_broker::IDENTITY_CLAIMS_TOO_LARGE),
            ));
        }
        Err(e) => {
            let reason = mint_failure_reason(&e);
            if reason == Reason::PrincipalDisabled {
                return Err(refuse(state, principal, &claims.via, &resource, reason).await);
            }
            tracing::error!(error = %e, capability = ?y, "minting the callee identity failed (fail closed)");
            return Err(reason);
        }
    };
    let delegation = if cap.uses.is_empty() {
        None
    } else {
        let parent = extract_token(headers).unwrap_or_default();
        match mint_child(state, &claims, y, child_depth, &parent) {
            Ok(t) => Some(t),
            Err(e) => {
                // The turn loop's per-call posture: a result the caller can recover from.
                tracing::error!(error = ?e, capability = ?y, "minting a child delegation failed");
                return Ok(jsonrpc_result(
                    req.id,
                    is_error_result("capability call failed: delegation unavailable"),
                ));
            }
        }
    };
    // Only the delegation's own turn id is forwarded; the caller's `_meta` never is.
    let call = CallContext {
        turn_id: claims.turn_id.clone(),
        ..Default::default()
    };
    let epoch = state.health.epoch(y);
    let called = state
        .capabilities
        .call_tool(
            &cap.endpoint,
            &identity,
            raw,
            arguments,
            delegation.as_deref(),
            &call,
        )
        .await;
    state.health.record_outcome(y, epoch, Source::Call, &called); // spec 9.1 site 5
    let value = match called {
        Ok(r) => json!({"content": r.content, "isError": r.is_error}),
        Err(e) => {
            tracing::warn!(error = ?e, capability = ?y, "gateway tools/call: the callee failed");
            is_error_result("capability call failed")
        }
    };
    Ok(jsonrpc_result(req.id, value))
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

    fn caps(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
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
        DelegationClaims {
            sub: uuid::Uuid::new_v4().to_string(),
            via: "capability:a".into(),
            mode: DelegationMode::Service,
            turn_id: None,
            channel_instance: None,
            conversation_ref: None,
            depth: 1,
            epoch: Some(0),
            task_id: None,
        }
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
        DelegationClaims {
            sub: p.to_string(),
            via: "capability:a".into(),
            mode: DelegationMode::Turn,
            turn_id: Some("t".into()),
            channel_instance: channel.map(Into::into),
            conversation_ref: Some("conv".into()),
            depth: 1,
            epoch: None,
            task_id: None,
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
        let child = mint_child(&st, &c, "b", 2, &parent).unwrap();
        assert_eq!(token_exp(&child), token_exp(&parent), "exp is identical");
        let v = st.keyring.verify_delegation(&child).unwrap();
        assert_eq!(
            (v.via.as_str(), v.depth, v.sub),
            ("capability:b", 2, c.sub.clone())
        );
        // Negative controls: unusable / already-expired parents mint nothing.
        assert!(mint_child(&st, &c, "b", 2, "garbage").is_err());
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        let past = format!("h.{}.s", URL_SAFE_NO_PAD.encode(br#"{"exp":1}"#));
        assert!(mint_child(&st, &c, "b", 2, &past).is_err());
    }
}
