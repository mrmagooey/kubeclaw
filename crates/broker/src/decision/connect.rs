//! CONNECT to a tunnel entry: the capability token (`verify_tunnel`, read only from the token header), the entry
//! check, the tunnel address policy (one pinned address, the whole attempt fails on any denied or non-IPv4 address)
//! and the per-entry concurrency slot. Every refusal is an empty body and writes the `tunnel_audit` line the handler
//! always wrote; the allowed, dial-failed and close lines are the data plane's.

use axum::http::{header, HeaderValue, StatusCode};
use kubeclaw_proto::TOKEN_HEADER;

use super::address::{check, check_connect, AddrRefusal, AddressPolicy, DialFilter};
use super::job::{job_gate, JobRef};
use super::scope::{gate_connect, refuse_connect, Layer, ScopeRefusal, ScopeView};
use super::{
    Allow, AuditCtx, CapKind, CapSlot, DecisionCtx, Deny, RequestMeta, Route, Scheme, TimeoutClass,
    Verdict,
};
use crate::catalog::CatalogEntry;
use crate::connect::{
    audit_public_connect, audit_tunnel, find_tunnel_entry, normalize_authority, ConnectKind,
    TunnelConcurrency, MAX_PUBLIC_CONNECTS_PER_PRINCIPAL,
};
use crate::egress_report::{Actor, Reason, Who};
use crate::public::{connect_candidates, connect_credential, parse_ipv4_literal};
use crate::token::Claims;

/// True when `target` (a raw CONNECT authority) names a tunnel entry.
pub(crate) fn names_tunnel_entry(ctx: &DecisionCtx<'_>, target: &str) -> bool {
    normalize_authority(target)
        .is_some_and(|(host, port)| find_tunnel_entry(&ctx.0.catalog, &host, port).is_some())
}

/// The id of the tunnel entry a CONNECT authority names, if any (the metrics label of its refusals).
pub(crate) fn tunnel_entry_id(ctx: &DecisionCtx<'_>, target: &str) -> Option<String> {
    let (host, port) = normalize_authority(target)?;
    find_tunnel_entry(&ctx.0.catalog, &host, port).map(|e| e.id.clone())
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
    let (claims, job) = authenticate(ctx, meta, entry, &named).await?;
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
        job,
    })
}

/// Reached only when the caller already matched an entry; a miss is a bug, not a client error.
fn internal() -> Deny {
    Deny::empty(StatusCode::INTERNAL_SERVER_ERROR, Reason::UpstreamError)
}

/// T3/T13(ii)/T19: a tunnel requires a capability token naming the entry, verified with `verify_tunnel`, never
/// `verify`, so a `typ=broker` token cannot open a tunnel. Only the token header counts: `Proxy-Authorization` is
/// ignored. The job gate follows; a tunnel token is never a Job token, so it passes, and a refusal has no body.
async fn authenticate(
    ctx: &DecisionCtx<'_>,
    meta: &RequestMeta,
    entry: &CatalogEntry,
    named: &str,
) -> Result<(Claims, Option<JobRef>), Deny> {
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
    match job_gate(ctx, &claims, meta.peer, &entry.id).await {
        Ok(job) => Ok((claims, job)),
        Err(deny) => {
            denied(Who::of(&claims), &entry.id, named, deny.reason);
            Err(deny.without_body())
        }
    }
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
    let refusal = match check(ctx, policy, host, port, &DialFilter::None).await {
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
        // Only a scope filter produces this and the tunnel route passes none.
        AddrRefusal::Scope(_) => (Reason::OutOfScope, format!("{host}:{port}")),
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

/// Decides a CONNECT whose authority names no tunnel entry: a public or tcp entry (H5), reached with a `typ=broker`
/// token from `x-kubeclaw-token` or `Proxy-Authorization`.
pub(crate) async fn public_or_tcp(ctx: &DecisionCtx<'_>, meta: &RequestMeta) -> Verdict {
    match public_run(ctx, meta).await {
        Ok(allow) => Verdict::Allow(Box::new(allow)),
        Err(deny) => Verdict::Deny(deny),
    }
}

/// The audit line of a public or tcp refusal; `host` is the requested `host:port`, `dest` is `-` before an address was
/// picked.
fn pc_denied(kind: ConnectKind, who: Who<'_>, entry: &str, hp: &str, dest: &str, reason: Reason) {
    audit_public_connect(kind, who, entry, hp, dest, "denied", Some(reason));
}

async fn public_run(ctx: &DecisionCtx<'_>, meta: &RequestMeta) -> Result<Allow, Deny> {
    let Some((host, port)) = normalize_authority(&meta.target) else {
        return Err(unparsed_authority(ctx, meta).await);
    };
    let hp = format!("{host}:{port}");
    // T3/T10: a strict IPv4 literal can only be admitted by a tcp entry; every denial of one is kind=tcp.
    let literal = parse_ipv4_literal(&host);
    let denied_kind = if literal.is_some() {
        ConnectKind::Tcp
    } else {
        ConnectKind::Public
    };
    let (claims, job) = pc_authenticate(ctx, meta, &hp, denied_kind).await?;
    let who = Who::of(&claims);
    let candidates = pc_candidates(ctx, &claims, &host, port, &hp, literal.is_some())?;
    let miss_kind = ConnectKind::denial(literal.is_some(), &candidates);
    // The scope's name and CIDR phase, before anything resolves. The canonical host it admits is the one resolved; the
    // raw authority (normalised differently) is never dialled.
    let view = ScopeView::of(&claims);
    let admit = gate_connect(&view, &host, port, who, miss_kind)?;
    let literal = parse_ipv4_literal(admit.host()).filter(|_| literal.is_some());
    let filter = DialFilter::Scope(&admit);
    let picked = check_connect(
        ctx,
        &candidates,
        literal,
        admit.host(),
        admit.port(),
        &filter,
    )
    .await;
    let (entry, addr) = match picked {
        Ok(picked) => picked,
        Err(AddrRefusal::Scope(refusal)) => {
            return Err(refuse_connect(
                who,
                miss_kind,
                "unknown",
                &hp,
                &refusal,
                Layer::Scope,
            ))
        }
        Err(refusal) => {
            let reason = match refusal {
                AddrRefusal::Resolution(_) => Reason::DnsFailed,
                AddrRefusal::Denied { not_ipv4: true, .. } => Reason::NotIpv4,
                AddrRefusal::Denied { .. } => Reason::DenyList,
                // The `Scope` arm above already took every scope refusal; kept total, and labelled as one.
                AddrRefusal::Scope(_) => Reason::OutOfScope,
            };
            pc_denied(miss_kind, who, "unknown", &hp, "-", reason);
            return Err(Deny::empty(StatusCode::FORBIDDEN, reason));
        }
    };
    let kind = ConnectKind::of(entry);
    // H9/T9: one counter for both kinds, keyed per entry and principal.
    let key = format!("{}\n{}", entry.id, claims.sub);
    let permit = TunnelConcurrency::try_acquire_capped(
        &ctx.0.public_connect_concurrency,
        &key,
        MAX_PUBLIC_CONNECTS_PER_PRINCIPAL,
    );
    let Some(permit) = permit else {
        pc_denied(
            kind,
            who,
            &entry.id,
            &hp,
            &addr.to_string(),
            Reason::CapReached,
        );
        // The old handler had set the metrics label to the chosen entry before the cap check.
        let deny = Deny::empty(StatusCode::SERVICE_UNAVAILABLE, Reason::CapReached);
        return Err(deny.with_entry_label(&entry.id));
    };
    Ok(pc_allow(
        entry,
        &claims,
        hp,
        addr,
        kind,
        CapSlot {
            kind: CapKind::PublicConnect,
            key,
            permit,
        },
        job,
    ))
}

fn pc_allow(
    entry: &CatalogEntry,
    claims: &Claims,
    hp: String,
    addr: std::net::SocketAddr,
    kind: ConnectKind,
    slot: CapSlot,
    job: Option<JobRef>,
) -> Allow {
    Allow {
        route: Route::PublicConnect,
        entry_id: entry.id.clone(),
        actor: Some(Actor::of(claims)),
        dial: vec![addr],
        scheme: Scheme::Tcp,
        authority: hp,
        path_and_query: String::new(),
        set_headers: Vec::new(),
        remove_headers: Vec::new(),
        body: None,
        needs_body: false,
        cap: Some(slot),
        timeout: TimeoutClass::Public,
        audit: AuditCtx {
            who: Some(Actor::of(claims)),
            entry_label: entry.id.clone(),
            dest: addr.to_string(),
            kind: kind.as_str().to_string(),
            dynamic: None,
        },
        job,
    }
}

/// H3/H6/H2: the credential (the token header beats `Proxy-Authorization`), then `verify` (typ broker), never
/// `verify_tunnel`, then the job gate. No credential is the standard proxy challenge; a valid TUNNEL token on a non-tunnel authority keeps
/// its 404 and the tunnel-style denial line (plan ruling S4).
async fn pc_authenticate(
    ctx: &DecisionCtx<'_>,
    meta: &RequestMeta,
    hp: &str,
    denied_kind: ConnectKind,
) -> Result<(Claims, Option<JobRef>), Deny> {
    let Some(token) = connect_credential(&meta.headers) else {
        pc_denied(
            denied_kind,
            Who::ANON,
            "unknown",
            hp,
            "-",
            Reason::NoCredential,
        );
        let mut deny = Deny::empty(
            StatusCode::PROXY_AUTHENTICATION_REQUIRED,
            Reason::NoCredential,
        );
        deny.headers.push((
            header::PROXY_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"kubeclaw\""),
        ));
        return Err(deny);
    };
    match ctx.0.keyring.verify(&token) {
        Ok(claims) => match job_gate(ctx, &claims, meta.peer, "unknown").await {
            Ok(job) => Ok((claims, job)),
            Err(deny) => {
                pc_denied(
                    denied_kind,
                    Who::of(&claims),
                    "unknown",
                    hp,
                    "-",
                    deny.reason,
                );
                Err(deny.without_body())
            }
        },
        Err(e) => {
            crate::metrics::token_rejected(&e);
            if ctx.0.keyring.verify_tunnel(&token).is_ok() {
                audit_tunnel(
                    "connect",
                    Who::ANON,
                    "unknown",
                    hp,
                    "denied",
                    Some(Reason::InvalidToken),
                );
                return Err(Deny::empty(StatusCode::NOT_FOUND, Reason::InvalidToken));
            }
            pc_denied(
                denied_kind,
                Who::ANON,
                "unknown",
                hp,
                "-",
                Reason::InvalidToken,
            );
            Err(Deny::empty(StatusCode::FORBIDDEN, Reason::InvalidToken))
        }
    }
}

/// An authority without a parseable port. An unscoped token keeps the old answer (an internal error); a scoped token's
/// request is out of its scope, whatever the target says, so the CONNECT refuses like any other out-of-scope one.
async fn unparsed_authority(ctx: &DecisionCtx<'_>, meta: &RequestMeta) -> Deny {
    let scoped = connect_credential(&meta.headers)
        .and_then(|token| ctx.0.keyring.verify(&token).ok())
        .filter(|claims| matches!(ScopeView::of(claims), ScopeView::Scoped { .. }));
    let Some(claims) = scoped else {
        return internal();
    };
    // A revoked or foreign-pod token is refused as such, not as out of scope.
    if let Err(deny) = job_gate(ctx, &claims, meta.peer, "unknown").await {
        let target = crate::proxy::escape_for_audit_line(&meta.target);
        pc_denied(
            ConnectKind::Public,
            Who::of(&claims),
            "unknown",
            &target,
            "-",
            deny.reason,
        );
        // The authority is not a `host:port`, so the line above reported nothing.
        if !crate::egress_report::is_host_port(&target) {
            crate::egress_report::report(
                "unknown",
                super::path::UNKNOWN_DEST,
                deny.reason,
                Who::of(&claims),
            );
        }
        return deny.without_body();
    }
    refuse_connect(
        Who::of(&claims),
        ConnectKind::Public,
        "unknown",
        &crate::proxy::escape_for_audit_line(&meta.target),
        &ScopeRefusal::OutOfScope,
        Layer::Scope,
    )
}

/// T3/T8: a strict IPv4 literal or a valid DNS name, then the public and tcp entries the token's credentials name and
/// whose own rule admits `host:port`, in catalog order.
fn pc_candidates<'a>(
    ctx: &'a DecisionCtx<'_>,
    claims: &Claims,
    host: &str,
    port: u16,
    hp: &str,
    literal: bool,
) -> Result<Vec<&'a CatalogEntry>, Deny> {
    let who = Who::of(claims);
    if !literal && crate::dynamic::validate_host(host).is_err() {
        pc_denied(
            ConnectKind::Public,
            who,
            "unknown",
            hp,
            "-",
            Reason::NotAdmitted,
        );
        return Err(Deny::empty(StatusCode::FORBIDDEN, Reason::NotAdmitted));
    }
    let candidates = connect_candidates(&ctx.0.catalog, &claims.creds, host, port);
    if candidates.is_empty() {
        let kind = if literal {
            ConnectKind::Tcp
        } else {
            ConnectKind::Public
        };
        pc_denied(kind, who, "unknown", hp, "-", Reason::NotAdmitted);
        return Err(Deny::empty(StatusCode::FORBIDDEN, Reason::NotAdmitted));
    }
    Ok(candidates)
}

#[cfg(test)]
#[path = "connect_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "public_connect_tests.rs"]
mod public_tests;
