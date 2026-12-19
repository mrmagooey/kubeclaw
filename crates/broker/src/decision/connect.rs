//! CONNECT to a tunnel entry: the capability token (`verify_tunnel`, read only from the token header), the entry
//! check, the tunnel address policy (one pinned address, the whole attempt fails on any denied or non-IPv4 address)
//! and the per-entry concurrency slot. Every refusal is an empty body and writes the `tunnel_audit` line the handler
//! always wrote; the allowed, dial-failed and close lines are the data plane's.

use axum::http::StatusCode;
use kubeclaw_proto::TOKEN_HEADER;

use super::address::{check, AddrRefusal, AddressPolicy};
use super::{
    Allow, AuditCtx, CapKind, CapSlot, DecisionCtx, Deny, RequestMeta, Route, Scheme, TimeoutClass,
    Verdict,
};
use crate::catalog::CatalogEntry;
use crate::connect::{audit_tunnel, find_tunnel_entry, normalize_authority, TunnelConcurrency};
use crate::egress_report::{Actor, Reason, Who};
use crate::token::Claims;

/// True when `target` (a raw CONNECT authority) names a tunnel entry.
pub(crate) fn names_tunnel_entry(ctx: &DecisionCtx<'_>, target: &str) -> bool {
    normalize_authority(target)
        .is_some_and(|(host, port)| find_tunnel_entry(&ctx.0.catalog, &host, port).is_some())
}

/// Decides a CONNECT whose authority names a tunnel entry (see [`names_tunnel_entry`]).
pub(crate) async fn tunnel(ctx: &DecisionCtx<'_>, meta: &RequestMeta) -> Verdict {
    match run(ctx, meta).await {
        Ok(allow) => Verdict::Allow(Box::new(allow)),
        Err(deny) => Verdict::Deny(deny),
    }
}

/// The audit line of a refusal.
fn denied(who: Who<'_>, entry_id: &str, dest: &str, reason: Reason) {
    audit_tunnel("connect", who, entry_id, dest, "denied", Some(reason));
}

async fn run(ctx: &DecisionCtx<'_>, meta: &RequestMeta) -> Result<Allow, Deny> {
    let (host, port) = normalize_authority(&meta.target).ok_or_else(internal)?;
    let entry = find_tunnel_entry(&ctx.0.catalog, &host, port).ok_or_else(internal)?;
    let named = format!("{host}:{port}");
    let claims = authenticate(ctx, meta, entry, &named)?;
    let dial = resolve(ctx, entry, &claims, &host, port).await?;
    let addr = dial[0];
    let slot = take_slot(ctx, entry, &claims, addr)?;
    Ok(Allow {
        route: Route::Tunnel,
        entry_id: entry.id.clone(),
        actor: Some(Actor::of(&claims)),
        dial: vec![addr],
        scheme: Scheme::Tcp,
        authority: named,
        path_and_query: String::new(),
        set_headers: Vec::new(),
        remove_headers: Vec::new(),
        body: None,
        needs_body: false,
        cap: Some(slot),
        timeout: TimeoutClass::None,
        audit: AuditCtx {
            who: Some(Actor::of(&claims)),
            entry_label: entry.id.clone(),
            dest: addr.to_string(),
            kind: "tunnel".to_string(),
            dynamic: None,
        },
    })
}

/// Reached only when the caller already matched an entry; a miss is a bug, not a client error.
fn internal() -> Deny {
    Deny::empty(StatusCode::INTERNAL_SERVER_ERROR, Reason::UpstreamError)
}

/// T3/T13(ii)/T19: a tunnel requires a capability token naming the entry, verified with `verify_tunnel`, never
/// `verify`, so a `typ=broker` token cannot open a tunnel. Only the token header counts: `Proxy-Authorization` is
/// ignored.
fn authenticate(
    ctx: &DecisionCtx<'_>,
    meta: &RequestMeta,
    entry: &CatalogEntry,
    named: &str,
) -> Result<Claims, Deny> {
    let Some(token) = meta.headers.get(TOKEN_HEADER).and_then(|v| v.to_str().ok()) else {
        denied(Who::ANON, &entry.id, named, Reason::NoCredential);
        return Err(Deny::empty(StatusCode::UNAUTHORIZED, Reason::NoCredential));
    };
    let claims = match ctx.0.keyring.verify_tunnel(token) {
        Ok(claims) => claims,
        Err(e) => {
            crate::metrics::token_rejected(&e);
            denied(Who::ANON, &entry.id, named, Reason::InvalidToken);
            return Err(Deny::empty(StatusCode::FORBIDDEN, Reason::InvalidToken));
        }
    };
    if !claims.creds.iter().any(|c| c == &entry.id) {
        crate::metrics::token_rejected_with("not_authorized");
        denied(Who::of(&claims), &entry.id, named, Reason::NotAdmitted);
        return Err(Deny::empty(StatusCode::FORBIDDEN, Reason::NotAdmitted));
    }
    Ok(claims)
}

/// T4/T5: resolve at connect time, check every resolved address, hand back exactly the address that was checked. A
/// refusal's audit `dest` is the offending address, or the requested authority when no address resolved.
async fn resolve(
    ctx: &DecisionCtx<'_>,
    entry: &CatalogEntry,
    claims: &Claims,
    host: &str,
    port: u16,
) -> Result<Vec<std::net::SocketAddr>, Deny> {
    let policy = AddressPolicy::Tunnel { exempt: false };
    let refusal = match check(ctx, policy, host, port).await {
        Ok(dial) => return Ok(dial),
        Err(refusal) => refusal,
    };
    let (reason, dest) = match &refusal {
        AddrRefusal::Resolution(detail) => {
            // Operator diagnostic only: never on the audit line or in the 403.
            eprintln!("kubeclaw-broker: tunnel resolve_and_check failed: {detail}");
            (Reason::DnsFailed, format!("{host}:{port}"))
        }
        AddrRefusal::Denied { not_ipv4, addr } => {
            let reason = if *not_ipv4 {
                Reason::NotIpv4
            } else {
                Reason::DenyList
            };
            let dest = addr.map_or_else(|| format!("{host}:{port}"), |a| a.to_string());
            (reason, dest)
        }
    };
    denied(Who::of(claims), &entry.id, &dest, reason);
    Err(Deny::empty(StatusCode::FORBIDDEN, reason))
}

/// T8: the per-entry concurrency cap, checked after the token and the address so a capped-out entry never leaks
/// whether an unauthorized or denied attempt would otherwise have succeeded.
fn take_slot(
    ctx: &DecisionCtx<'_>,
    entry: &CatalogEntry,
    claims: &Claims,
    addr: std::net::SocketAddr,
) -> Result<CapSlot, Deny> {
    match TunnelConcurrency::try_acquire(&ctx.0.tunnel_concurrency, &entry.id) {
        Some(permit) => Ok(CapSlot {
            kind: CapKind::Tunnel,
            key: entry.id.clone(),
            permit,
        }),
        None => {
            denied(
                Who::of(claims),
                &entry.id,
                &addr.to_string(),
                Reason::CapReached,
            );
            Err(Deny::empty(
                StatusCode::SERVICE_UNAVAILABLE,
                Reason::CapReached,
            ))
        }
    }
}

#[cfg(test)]
#[path = "connect_tests.rs"]
mod tests;
