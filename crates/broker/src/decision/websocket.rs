//! WebSocket upgrade handshakes: the route, the Host-only and opt-in checks, the capability token, the address
//! policy (one pinned address; a cluster-local name skips the deny-list), the per-entry pipe cap and credential
//! stamping, in the order the handler always ran them. Every refusal keeps the `ws` audit line it always wrote; the
//! relayed, allowed, dial and close lines are the data plane's. The handshake's `Sec-WebSocket-*`, `Connection` and
//! `Upgrade` headers are rebuilt by the dialer, so this mode removes only the fixed names.

use axum::body::Bytes;
use axum::http::StatusCode;

use super::address::{check, AddrRefusal, AddressPolicy, DialFilter};
use super::headers::{removal_list, remove_method_overrides};
use super::job::{job_gate, JobRef};
use super::path::header_changes;
use super::scope::{gate_http, refuse, Admit, Layer, ScopeView};
use super::stamp::stamp_static;
use super::token::{verify_capability, TokenDeny};
use super::{
    Allow, AuditCtx, CapKind, CapSlot, DecisionCtx, Deny, Mode, RequestMeta, Route, Scheme,
    TimeoutClass, Verdict,
};
use crate::catalog::{CatalogEntry, Destination, UpstreamScheme};
use crate::connect::{audit_tunnel, TunnelConcurrency};
use crate::egress_report::{host_port, Actor, Reason, Who};
use crate::token::Claims;

/// Decides a WebSocket upgrade handshake. The handler has already refused a handshake that carries a body.
pub(crate) async fn decide_websocket(ctx: &DecisionCtx<'_>, meta: &RequestMeta) -> Verdict {
    match run(ctx, meta).await {
        Ok(allow) => Verdict::Allow(Box::new(allow)),
        Err(deny) => Verdict::Deny(deny),
    }
}

/// The audit line of a refusal.
fn denied(who: Who<'_>, entry_id: &str, dest: &str, reason: Reason) {
    audit_tunnel("ws", who, entry_id, dest, "denied", Some(reason));
}

async fn run(ctx: &DecisionCtx<'_>, meta: &RequestMeta) -> Result<Allow, Deny> {
    let path = meta.target.split('?').next().unwrap_or("");
    let Some((entry, upstream_path)) = ctx.0.catalog.route(path) else {
        return Err(Deny::text(
            StatusCode::NOT_FOUND,
            "no catalog entry for this path",
            Reason::NotAdmitted,
        ));
    };
    // Same traversal refusal as the path and public routes: the matcher and the dialler must never read `..` differently.
    if crate::proxy::has_dotdot_segment(&upstream_path) {
        return Err(Deny::text(
            StatusCode::BAD_REQUEST,
            "path traversal is not allowed",
            Reason::NotAdmitted,
        ));
    }
    let (host, port) = check_entry(entry, path)?;
    let dest = format!("{host}:{port}");
    let (claims, job) = authenticate(ctx, meta, entry, &dest).await?;
    let actor = claims.as_ref().map(Actor::of);
    let who = Actor::who(&actor);
    let view = ScopeView::of_claims(claims.as_ref());
    // The handshake path is matched as it will be forwarded, before anything resolves or takes a slot.
    let mut path_and_query = super::path::remove_dot_segments(&upstream_path);
    let gate = gate_http(
        &view,
        entry,
        &meta.method,
        &upstream_path,
        &path_and_query,
        host,
        port,
        who,
        Route::WebSocket,
    )?;
    let addr = resolve(ctx, entry, who, &gate.admit, meta.method.as_str()).await?;
    let slot = take_slot(ctx, entry, who, addr)?;
    let stamped = stamp(ctx, meta, entry, who, addr, gate.rules_apply).await?;
    if let Some(query) = stamped.query.as_deref() {
        path_and_query.push('?');
        path_and_query.push_str(query);
    }
    Ok(Allow {
        route: Route::WebSocket,
        entry_id: entry.id.clone(),
        audit: AuditCtx {
            who: actor.clone(),
            entry_label: entry.id.clone(),
            dest: addr.to_string(),
            kind: "ws".to_string(),
            dynamic: None,
        },
        actor,
        dial: vec![addr],
        scheme: match entry.scheme {
            UpstreamScheme::Http => Scheme::Plain,
            UpstreamScheme::Https => Scheme::Tls,
        },
        authority: dest,
        path_and_query,
        set_headers: stamped.set_headers,
        remove_headers: stamped.remove_headers,
        body: None,
        needs_body: false,
        cap: Some(slot),
        timeout: TimeoutClass::None,
        job,
    })
}

/// Spec delta 1: only a Host entry that opted in takes upgrades, whatever the schema gate let through. Returns the
/// dial host and port.
fn check_entry<'a>(entry: &'a CatalogEntry, path: &str) -> Result<(&'a str, u16), Deny> {
    let Destination::Host { host, port } = &entry.destination else {
        denied(Who::ANON, &entry.id, path, Reason::NotAdmitted);
        return Err(Deny::opaque(
            StatusCode::FORBIDDEN,
            format!(
                "entry '{}' is not a Host destination; websocket upgrades are Host-only",
                entry.id
            ),
            "destination not allowed",
            Reason::NotAdmitted,
        ));
    };
    if !entry.websocket {
        denied(
            Who::ANON,
            &entry.id,
            &format!("{host}:{port}"),
            Reason::NotAdmitted,
        );
        return Err(Deny::opaque(
            StatusCode::FORBIDDEN,
            format!("entry '{}' has not opted into websocket upgrades", entry.id),
            "destination not allowed",
            Reason::NotAdmitted,
        ));
    }
    Ok((host, *port))
}

/// Token verification, gated by `auth_required()`, then the job gate. A refusal is audited here with the identity it
/// carries.
async fn authenticate(
    ctx: &DecisionCtx<'_>,
    meta: &RequestMeta,
    entry: &CatalogEntry,
    dest: &str,
) -> Result<(Option<Claims>, Option<JobRef>), Deny> {
    if !entry.auth_required() {
        return Ok((None, None));
    }
    let (deny, actor) = match verify_capability(&meta.headers, &ctx.0.keyring, &entry.id) {
        Ok(claims) => match job_gate(ctx, &claims, meta.peer, &entry.id).await {
            Ok(job) => return Ok((Some(claims), job)),
            Err(deny) => (deny, Some(Actor::of(&claims))),
        },
        Err(refusal) => {
            let TokenDeny { deny, actor } = *refusal;
            (deny, actor)
        }
    };
    denied(Actor::who(&actor), &entry.id, dest, deny.reason);
    Err(deny)
}

/// I10/T4/T5: the tunnel pattern, with the entry's own `.svc.cluster.local` exemption (spec W1: a WebSocket resolves
/// under the same policy as the entry's ordinary requests).
async fn resolve(
    ctx: &DecisionCtx<'_>,
    entry: &CatalogEntry,
    who: Who<'_>,
    admit: &Admit<'_>,
    method: &str,
) -> Result<std::net::SocketAddr, Deny> {
    // The canonical host the scope admitted is the one resolved, never the raw authority.
    let host = admit.host();
    let port = admit.port();
    let exempt = crate::dns_filter::is_cluster_local_exempt(host);
    let policy = AddressPolicy::Tunnel { exempt };
    let reason = match check(ctx, policy, host, port, &DialFilter::Scope(admit)).await {
        Ok(dial) => match dial.first() {
            Some(addr) => return Ok(*addr),
            None => Reason::OutOfScope,
        },
        Err(AddrRefusal::Scope(refusal)) => {
            return Err(refuse(
                who,
                Route::WebSocket,
                &entry.id,
                &host_port(host, port),
                &refusal,
                Layer::Scope,
                method,
            ))
        }
        Err(AddrRefusal::Resolution(_)) => Reason::DnsFailed,
        Err(AddrRefusal::Denied { not_ipv4: true, .. }) => Reason::NotIpv4,
        Err(AddrRefusal::Denied { .. }) => Reason::DenyList,
    };
    denied(who, &entry.id, &format!("{host}:{port}"), reason);
    Err(Deny::opaque(
        StatusCode::FORBIDDEN,
        format!("entry '{}': destination rejected", entry.id),
        "destination not allowed",
        reason,
    ))
}

/// The per-entry pipe cap, after the address so a capped-out entry never leaks whether a denied attempt would have
/// succeeded. The slot is returned when the verdict (or this function's later error) drops it.
fn take_slot(
    ctx: &DecisionCtx<'_>,
    entry: &CatalogEntry,
    who: Who<'_>,
    addr: std::net::SocketAddr,
) -> Result<CapSlot, Deny> {
    match TunnelConcurrency::try_acquire(&ctx.0.ws_concurrency, &entry.id) {
        Some(permit) => Ok(CapSlot {
            kind: CapKind::WebSocket,
            key: entry.id.clone(),
            permit,
        }),
        None => {
            denied(who, &entry.id, &addr.to_string(), Reason::CapReached);
            Err(Deny::text(
                StatusCode::SERVICE_UNAVAILABLE,
                "too many open websocket pipes for this entry",
                Reason::CapReached,
            ))
        }
    }
}

/// What stamping decided about the handshake.
struct Stamped {
    set_headers: Vec<(axum::http::HeaderName, axum::http::HeaderValue)>,
    remove_headers: Vec<axum::http::HeaderName>,
    query: Option<String>,
}

/// A WebSocket handshake has no body; the positions a websocket entry may carry (header, named header, query) never
/// touch one. A stamping failure is audited with the pinned address.
async fn stamp(
    ctx: &DecisionCtx<'_>,
    meta: &RequestMeta,
    entry: &CatalogEntry,
    who: Who<'_>,
    addr: std::net::SocketAddr,
    rules_apply: bool,
) -> Result<Stamped, Deny> {
    let mut remove_headers = removal_list(&meta.headers, Mode::WebSocket);
    if rules_apply {
        remove_method_overrides(&meta.headers, &mut remove_headers);
    }
    let mut scratch = meta.headers.clone();
    for name in &remove_headers {
        scratch.remove(name);
    }
    let before = scratch.clone();
    let mut query = meta.target.split_once('?').map(|(_, q)| q.to_owned());
    if let Some(secret_ref) = &entry.credential_ref {
        let mut body: Option<Bytes> = None;
        let result =
            stamp_static(ctx, entry, secret_ref, &mut query, &mut body, &mut scratch).await;
        if let Err(deny) = result {
            denied(who, &entry.id, &addr.to_string(), Reason::NoCredential);
            return Err(deny);
        }
    }
    let (set_headers, removed) = header_changes(&before, &scratch);
    remove_headers.extend(removed);
    Ok(Stamped {
        set_headers,
        remove_headers,
        query,
    })
}

#[cfg(test)]
#[path = "websocket_tests.rs"]
mod tests;
