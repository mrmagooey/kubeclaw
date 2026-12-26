//! Static catalog routes (`/<entry>/<tail>` for a Host or Range entry): token, destination, deny-list, credential
//! stamping, then resolve and filter where the old handler dialled. Every step answers the status, body and audit
//! line the handler always did, in the same order.

use std::net::SocketAddr;

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

use super::address::{check, AddrRefusal, AddressPolicy, DialFilter};
use super::headers::{removal_list, remove_method_overrides};
use super::job::{job_gate, JobRef};
use super::scope::{gate_http, refuse, Admit, Layer, ScopeView};
use super::stamp::{needs_body, stamp_static};
use super::token::{verify_capability, TokenDeny};
use super::{
    Allow, AuditCtx, DecisionCtx, Deny, Mode, RequestMeta, Route, Scheme, TimeoutClass, Verdict,
};
use crate::catalog::{CatalogEntry, Destination, UpstreamScheme};
use crate::egress_report::{host_port, literal_denial_reason, Actor, Reason};
use crate::proxy::{audit_line, has_dotdot_segment};
use crate::token::Claims;

/// Decides a request whose path routed to the Host or Range entry `entry` (`upstream_path` is what follows the
/// entry's prefix).
pub(crate) async fn decide_static(
    ctx: &DecisionCtx<'_>,
    meta: &RequestMeta,
    entry: &CatalogEntry,
    upstream_path: String,
) -> Verdict {
    match run(ctx, meta, entry, upstream_path).await {
        Ok(allow) => Verdict::Allow(Box::new(allow)),
        Err(deny) => Verdict::Deny(deny),
    }
}

async fn run(
    ctx: &DecisionCtx<'_>,
    meta: &RequestMeta,
    entry: &CatalogEntry,
    upstream_path: String,
) -> Result<Allow, Deny> {
    // Reject traversal before any token work: a hostile path never reaches verification.
    if has_dotdot_segment(&upstream_path) {
        return Err(Deny::text(
            StatusCode::BAD_REQUEST,
            "path traversal is not allowed",
            Reason::NotAdmitted,
        ));
    }
    let (claims, job) = authenticate(ctx, meta, entry, &upstream_path).await?;
    let actor = claims.as_ref().map(Actor::of);
    let view = ScopeView::of_claims(claims.as_ref());
    let (dial_host, dial_port, rest) = destination(entry, upstream_path, &actor)?;
    let dest = format!("{dial_host}:{dial_port}");
    let url_scheme = match entry.scheme {
        UpstreamScheme::Http => "http",
        UpstreamScheme::Https => "https",
    };
    // The path as it will go on the wire, computed before anything is stamped: what the rules match.
    let serialised = url_serialised(url_scheme, &dest, &rest);
    let serialised_path = serialised.split('?').next().unwrap_or("");
    let gate = gate_http(
        &view,
        entry,
        &meta.method,
        &rest,
        serialised_path,
        &dial_host,
        dial_port,
        Actor::who(&actor),
        Route::Static,
    )?;
    refuse_literal(ctx, entry, &actor, &dial_host, dial_port)?;
    let stamped = stamp(
        ctx,
        meta,
        entry,
        &actor,
        &dial_host,
        dial_port,
        gate.rules_apply,
    )
    .await?;
    let dial = if stamped.needs_body {
        Vec::new()
    } else {
        resolve(ctx, entry, &actor, &gate.admit, meta.method.as_str()).await?
    };
    let mut path_and_query = rest;
    if let Some(query) = stamped.query.as_deref() {
        path_and_query.push('?');
        path_and_query.push_str(query);
    }
    let path_and_query = url_serialised(url_scheme, &dest, &path_and_query);
    Ok(Allow {
        route: Route::Static,
        entry_id: entry.id.clone(),
        audit: AuditCtx {
            who: actor.clone(),
            entry_label: entry.id.clone(),
            dest: dest.clone(),
            kind: "static".to_string(),
            dynamic: None,
        },
        actor,
        dial,
        scheme: match entry.scheme {
            UpstreamScheme::Http => Scheme::Plain,
            UpstreamScheme::Https => Scheme::Tls,
        },
        authority: dest,
        path_and_query,
        set_headers: stamped.set_headers,
        remove_headers: stamped.remove_headers,
        body: stamped.body,
        needs_body: stamped.needs_body,
        cap: None,
        timeout: TimeoutClass::None,
        job,
    })
}

/// The path and query of a parsed URL exactly as the `url` crate serialises them: what reqwest puts on the wire (dot and
/// `%2e` segments removed, non-ASCII and other unsafe bytes percent-encoded, existing escapes kept).
pub(super) fn path_and_query_of(url: &reqwest::Url) -> String {
    let mut out = url.path().to_string();
    if let Some(q) = url.query() {
        out.push('?');
        out.push_str(q);
    }
    out
}

/// `path_and_query` as the Rust handler's reqwest sends it for `<scheme>://<authority><path_and_query>`. A string the
/// URL parser refuses is returned as it came (the handler's send then fails exactly as it always did).
pub(super) fn url_serialised(scheme: &str, authority: &str, path_and_query: &str) -> String {
    match reqwest::Url::parse(&format!("{scheme}://{authority}{path_and_query}")) {
        Ok(url) => path_and_query_of(&url),
        Err(_) => path_and_query.to_string(),
    }
}

/// RFC 3986 `remove_dot_segments` limited to `.`: drops every `.` segment (also `%2e` and `%2E`, decoded once), so the
/// plane that sends the path and the plane that parses it first (reqwest's URL parser) agree on the same bytes. A
/// trailing `.` leaves the trailing slash (`/a/.` is `/a/`); empty segments stay. `..` never reaches this: the
/// traversal check refused it. Takes the path only, no query.
pub(super) fn remove_dot_segments(path: &str) -> String {
    let is_dot = |seg: &str| seg == "." || seg.eq_ignore_ascii_case("%2e");
    if !path.split('/').any(is_dot) {
        return path.to_string();
    }
    let segments: Vec<&str> = path.split('/').collect();
    let last = segments.len() - 1;
    let mut kept: Vec<&str> = Vec::with_capacity(segments.len());
    for (i, seg) in segments.into_iter().enumerate() {
        if !is_dot(seg) {
            kept.push(seg);
        } else if i == last {
            kept.push("");
        }
    }
    kept.join("/")
}

/// Token verification, gated by `auth_required()` (not by `credential_ref`), then the job gate. A refusal is audited here.
async fn authenticate(
    ctx: &DecisionCtx<'_>,
    meta: &RequestMeta,
    entry: &CatalogEntry,
    upstream_path: &str,
) -> Result<(Option<Claims>, Option<JobRef>), Deny> {
    if !entry.auth_required() {
        return Ok((None, None));
    }
    let (deny, actor, gated) = match verify_capability(&meta.headers, &ctx.0.keyring, &entry.id) {
        Ok(claims) => match job_gate(ctx, &claims, meta.peer, &entry.id).await {
            Ok(job) => return Ok((Some(claims), job)),
            Err(deny) => (deny, Some(Actor::of(&claims)), true),
        },
        Err(refusal) => {
            let TokenDeny { deny, actor } = *refusal;
            (deny, actor, false)
        }
    };
    // Destination resolution has not run yet: a Host entry's dest is its static host:port, a Range entry's the
    // raw requested target. Other shapes were never audited here.
    let dest = match &entry.destination {
        Destination::Range { .. } => Some(raw_range_target(upstream_path).to_string()),
        Destination::Host { host, port } => Some(format!("{host}:{port}")),
        // A job-gate refusal is always audited and reported, whatever the entry's shape.
        _ if gated => Some(UNKNOWN_DEST.to_string()),
        _ => None,
    };
    // A range target that is not `ip:port` would be dropped by the reporter; a gate refusal is reported all the same.
    let dest = dest.map(|d| {
        if gated && !crate::egress_report::is_host_port(&d) {
            UNKNOWN_DEST.to_string()
        } else {
            d
        }
    });
    if let Some(dest) = dest {
        audit_line(
            Actor::who(&actor),
            &entry.id,
            &dest,
            "denied",
            Some(deny.reason),
        );
    }
    Err(deny)
}

/// The destination reported for a job-gate refusal where none is known: a host-less `host:port` the coordinator's event
/// validation accepts (port 0 would be dropped).
pub(super) const UNKNOWN_DEST: &str = "-:1";

/// Best-effort leading `<ip>:<port>` segment of a Range request, for a denial audit line only.
fn raw_range_target(upstream_path: &str) -> &str {
    let trimmed = upstream_path.strip_prefix('/').unwrap_or(upstream_path);
    trimmed.split_once('/').map_or(trimmed, |(seg, _)| seg)
}

/// The dial host and port: static for Host, parsed and validated from the path for Range (spec E3/E5/E7).
fn destination(
    entry: &CatalogEntry,
    upstream_path: String,
    actor: &Option<Actor>,
) -> Result<(String, u16, String), Deny> {
    match &entry.destination {
        Destination::Host { host, port } => Ok((host.clone(), *port, upstream_path)),
        Destination::Range { .. } => match entry.resolve_range_destination(&upstream_path) {
            Ok((addr, port, rest)) => Ok((addr.to_string(), port, rest)),
            Err(e) => {
                audit_line(
                    Actor::who(actor),
                    &entry.id,
                    raw_range_target(&upstream_path),
                    "denied",
                    Some(Reason::NotAdmitted),
                );
                Err(Deny::opaque(
                    StatusCode::FORBIDDEN,
                    format!("entry '{}': destination rejected: {e:?}", entry.id),
                    "destination not allowed",
                    Reason::NotAdmitted,
                ))
            }
        },
        Destination::Tunnel { .. } => Err(not_http(entry, "a Tunnel")),
        Destination::Verify { .. } => Err(not_http(entry, "a Verify")),
        // A Tcp entry is never routed over HTTP: answer like an unknown id.
        Destination::Tcp { .. } => Err(Deny::text(
            StatusCode::NOT_FOUND,
            "no catalog entry for this path",
            Reason::NotAdmitted,
        )),
        // Public entries have their own decision; they never reach this one.
        Destination::Public { .. } => Err(Deny::text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error",
            Reason::UpstreamError,
        )),
    }
}

fn not_http(entry: &CatalogEntry, what: &str) -> Deny {
    Deny::opaque(
        StatusCode::FORBIDDEN,
        format!(
            "entry '{}': is {what} destination, not reachable via ordinary HTTP",
            entry.id
        ),
        "destination not allowed",
        Reason::NotAdmitted,
    )
}

/// An internal-range denial, however it was caught: the audit line, then the opaque 403.
fn denied_destination(
    actor: &Option<Actor>,
    entry_id: &str,
    host: &str,
    port: u16,
    reason: Reason,
) -> Deny {
    audit_line(
        Actor::who(actor),
        entry_id,
        &host_port(host, port),
        "denied",
        Some(reason),
    );
    Deny::opaque(
        StatusCode::FORBIDDEN,
        format!(
            "entry '{entry_id}': destination '{host}' is not allowed by the internal-range deny-list"
        ),
        "destination not allowed",
        reason,
    )
}

/// A Host entry configured with an IP literal is checked here, before the secret is read: the client never resolves
/// a literal, so no other step would see it.
fn refuse_literal(
    ctx: &DecisionCtx<'_>,
    entry: &CatalogEntry,
    actor: &Option<Actor>,
    host: &str,
    port: u16,
) -> Result<(), Deny> {
    if !matches!(entry.destination, Destination::Host { .. }) {
        return Ok(());
    }
    let denied =
        crate::dns_filter::literal_host_denied(host, &ctx.0.internal_ranges, ctx.0.api_server);
    if denied == Some(true) {
        return Err(denied_destination(
            actor,
            &entry.id,
            host,
            port,
            literal_denial_reason(host),
        ));
    }
    Ok(())
}

/// What stamping decided about the request.
struct Stamped {
    set_headers: Vec<(HeaderName, HeaderValue)>,
    remove_headers: Vec<HeaderName>,
    body: Option<Bytes>,
    query: Option<String>,
    needs_body: bool,
}

/// Header differences between the stripped request headers and the stamped copy.
pub(super) fn header_changes(
    before: &HeaderMap,
    after: &HeaderMap,
) -> (Vec<(HeaderName, HeaderValue)>, Vec<HeaderName>) {
    let mut set = Vec::new();
    for name in after.keys() {
        let now: Vec<&HeaderValue> = after.get_all(name).iter().collect();
        let was: Vec<&HeaderValue> = before.get_all(name).iter().collect();
        if now != was {
            set.extend(now.into_iter().map(|v| (name.clone(), v.clone())));
        }
    }
    let removed = before
        .keys()
        .filter(|name| !after.contains_key(*name))
        .cloned()
        .collect();
    (set, removed)
}

/// Strips the request headers, reads and stamps the credential (when the entry has one) and reports the changes.
/// A Range entry's stamping failure is a security-relevant event and is audited here (spec E11).
async fn stamp(
    ctx: &DecisionCtx<'_>,
    meta: &RequestMeta,
    entry: &CatalogEntry,
    actor: &Option<Actor>,
    dial_host: &str,
    dial_port: u16,
    rules_apply: bool,
) -> Result<Stamped, Deny> {
    let mut remove_headers = removal_list(&meta.headers, Mode::Path);
    if rules_apply {
        remove_method_overrides(&meta.headers, &mut remove_headers);
    }
    let mut scratch = meta.headers.clone();
    for name in &remove_headers {
        scratch.remove(name);
    }
    let before = scratch.clone();
    let mut query = meta.target.split_once('?').map(|(_, q)| q.to_owned());
    let mut body = meta.body.clone();
    let mut stamped = Stamped {
        set_headers: Vec::new(),
        remove_headers: Vec::new(),
        body: None,
        query: query.clone(),
        needs_body: false,
    };
    if let Some(secret_ref) = &entry.credential_ref {
        if needs_body(&entry.position) && meta.body.is_none() {
            // Asked to stamp a body it was not given: no secret is read.
            stamped.remove_headers = remove_headers;
            stamped.needs_body = true;
            return Ok(stamped);
        }
        let result =
            stamp_static(ctx, entry, secret_ref, &mut query, &mut body, &mut scratch).await;
        if let Err(deny) = result {
            if matches!(entry.destination, Destination::Range { .. }) {
                audit_line(
                    Actor::who(actor),
                    &entry.id,
                    &format!("{dial_host}:{dial_port}"),
                    "denied",
                    Some(Reason::NoCredential),
                );
            }
            return Err(deny);
        }
    }
    let (set, removed) = header_changes(&before, &scratch);
    remove_headers.extend(removed);
    stamped.set_headers = set;
    stamped.remove_headers = remove_headers;
    stamped.query = query;
    stamped.body = if body == meta.body { None } else { body };
    Ok(stamped)
}

/// The step that replaces the old dial: resolve through the injectable resolver and filter. A failed lookup is a
/// 502 `error`; a fully refused answer is the 403 `denied` and counts `dns_denied`.
async fn resolve(
    ctx: &DecisionCtx<'_>,
    entry: &CatalogEntry,
    actor: &Option<Actor>,
    admit: &Admit<'_>,
    method: &str,
) -> Result<Vec<SocketAddr>, Deny> {
    // The canonical host the scope admitted is the one resolved and dialled, never the raw authority.
    let host = admit.host();
    let port = admit.port();
    let filter = DialFilter::Scope(admit);
    match check(ctx, AddressPolicy::StaticHttp, host, port, &filter).await {
        Ok(dial) => Ok(dial),
        Err(AddrRefusal::Scope(refusal)) => Err(refuse(
            Actor::who(actor),
            Route::Static,
            &entry.id,
            &host_port(host, port),
            &refusal,
            Layer::Scope,
            method,
        )),
        Err(AddrRefusal::Resolution(e)) => {
            audit_line(
                Actor::who(actor),
                &entry.id,
                &format!("{host}:{port}"),
                "error",
                Some(Reason::DnsFailed),
            );
            Err(Deny::opaque(
                StatusCode::BAD_GATEWAY,
                format!(
                    "upstream request to entry '{}' failed: dns error: {e}",
                    entry.id
                ),
                "upstream request failed",
                Reason::DnsFailed,
            ))
        }
        Err(AddrRefusal::Denied { not_ipv4, .. }) => {
            crate::metrics::dns_denied();
            let reason = if not_ipv4 {
                Reason::NotIpv4
            } else {
                Reason::DenyList
            };
            Err(denied_destination(actor, &entry.id, host, port, reason))
        }
    }
}

#[cfg(test)]
#[path = "path_tests.rs"]
mod tests;
