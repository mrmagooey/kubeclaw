//! Public catalog routes (`/<entry>/<dns-name>[:port]/<rest>` for a `public` entry): traversal, token (audited with the
//! public variant `host=- port=-`), the destination policy, the entry's client, the URL re-check, then resolve and
//! filter where the old handler dialled. Every step answers the status, body and audit line the handler always did.

use axum::http::{header, StatusCode};

use super::address::{check, AddrRefusal, AddressPolicy};
use super::headers::removal_list;
use super::token::{verify_capability, TokenDeny};
use super::{
    Allow, AuditCtx, DecisionCtx, Deny, Mode, RequestMeta, Route, Scheme, TimeoutClass, Verdict,
};
use crate::catalog::{parse_public_target, CatalogEntry, Destination, PublicError};
use crate::egress_report::{Actor, Reason};
use crate::proxy::{has_dotdot_segment, public_audit_line, PublicDecision};

/// Decides a request whose path routed to the public entry `entry` (`upstream_path` is what follows the entry's
/// prefix).
pub(crate) async fn decide_public(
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

/// What the destination policy accepted.
struct Target {
    host: String,
    port: u16,
    path: String,
}

async fn run(
    ctx: &DecisionCtx<'_>,
    meta: &RequestMeta,
    entry: &CatalogEntry,
    upstream_path: String,
) -> Result<Allow, Deny> {
    if has_dotdot_segment(&upstream_path) {
        return Err(Deny::text(
            StatusCode::BAD_REQUEST,
            "path traversal is not allowed",
            Reason::NotAdmitted,
        ));
    }
    let actor = authenticate(ctx, meta, entry)?;
    let target = destination(entry, &upstream_path, &actor)?;
    require_client(ctx, entry, &actor, &target)?;
    let query = meta.target.split_once('?').map(|(_, q)| q);
    let path_and_query = checked_url(entry, &actor, &target, query)?;
    let dial = resolve(ctx, entry, &actor, &target).await?;
    let mut remove_headers = removal_list(&meta.headers, Mode::Path);
    if !remove_headers.contains(&header::PROXY_AUTHORIZATION) {
        remove_headers.push(header::PROXY_AUTHORIZATION);
    }
    Ok(Allow {
        route: Route::Public,
        entry_id: entry.id.clone(),
        audit: AuditCtx {
            who: actor.clone(),
            entry_label: entry.id.clone(),
            dest: target.host.clone(),
            kind: format!("public:{}", target.port),
            dynamic: None,
        },
        actor,
        dial,
        scheme: Scheme::Tls,
        authority: format!("{}:{}", target.host, target.port),
        path_and_query,
        set_headers: Vec::new(),
        remove_headers,
        body: None,
        needs_body: false,
        cap: None,
        timeout: TimeoutClass::Public,
    })
}

/// Token verification (always: a public entry has no passthrough). A refusal is audited with `host=- port=-`: the
/// destination is never parsed before auth, so an unauthenticated caller cannot probe the host list.
fn authenticate(
    ctx: &DecisionCtx<'_>,
    meta: &RequestMeta,
    entry: &CatalogEntry,
) -> Result<Option<Actor>, Deny> {
    match verify_capability(&meta.headers, &ctx.0.keyring, &entry.id) {
        Ok(claims) => Ok(Some(Actor::of(&claims))),
        Err(refusal) => {
            let TokenDeny { deny, actor } = *refusal;
            public_audit_line(
                Actor::who(&actor),
                &entry.id,
                "-",
                None,
                PublicDecision::Denied,
                None,
                Some(deny.reason),
            );
            Err(deny)
        }
    }
}

/// The destination the entry's policy admits. A refusal names the validated host and port only when the shape checks
/// passed (the policy refused them).
fn destination(
    entry: &CatalogEntry,
    upstream_path: &str,
    actor: &Option<Actor>,
) -> Result<Target, Deny> {
    match entry.resolve_public_destination(upstream_path) {
        Ok((host, port, path)) => Ok(Target { host, port, path }),
        Err(e) => {
            let (host, port) = match e {
                PublicError::Malformed => ("-".to_string(), None),
                PublicError::HostNotAllowed | PublicError::PortNotAllowed => {
                    parse_public_target(upstream_path)
                        .map(|(h, p, _)| (h, Some(p)))
                        .unwrap_or(("-".to_string(), None))
                }
            };
            public_audit_line(
                Actor::who(actor),
                &entry.id,
                &host,
                port,
                PublicDecision::Denied,
                None,
                Some(Reason::NotAdmitted),
            );
            Err(Deny::opaque(
                StatusCode::FORBIDDEN,
                format!("entry '{}': destination rejected: {e:?}", entry.id),
                "destination not allowed",
                Reason::NotAdmitted,
            ))
        }
    }
}

/// The entry must have its own client: never a fallback to the static one.
fn require_client(
    ctx: &DecisionCtx<'_>,
    entry: &CatalogEntry,
    actor: &Option<Actor>,
    target: &Target,
) -> Result<(), Deny> {
    if ctx
        .0
        .public
        .as_ref()
        .is_some_and(|p| p.client(&entry.id).is_some())
    {
        return Ok(());
    }
    public_audit_line(
        Actor::who(actor),
        &entry.id,
        &target.host,
        Some(target.port),
        PublicDecision::Error,
        None,
        Some(Reason::UpstreamError),
    );
    Err(Deny::opaque(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!(
            "entry '{}': no public egress client (never falling back to the static client)",
            entry.id
        ),
        "upstream request failed",
        Reason::UpstreamError,
    ))
}

/// Builds the https URL (scheme hardcoded: a public entry is https only) and re-checks that it still names exactly
/// the validated scheme, host and port. Returns the path and query exactly as the parsed URL serialises them: the bytes
/// the Rust plane's reqwest sends (dot segments removed, the URL parser's own percent-encoding).
fn checked_url(
    entry: &CatalogEntry,
    actor: &Option<Actor>,
    target: &Target,
    query: Option<&str>,
) -> Result<String, Deny> {
    let mut path_and_query = target.path.clone();
    if let Some(query) = query {
        path_and_query.push('?');
        path_and_query.push_str(query);
    }
    let url = format!("https://{}:{}{path_and_query}", target.host, target.port);
    let refuse = |status, log_detail: String, public: &'static str| {
        public_audit_line(
            Actor::who(actor),
            &entry.id,
            &target.host,
            Some(target.port),
            PublicDecision::Denied,
            None,
            Some(Reason::NotAdmitted),
        );
        Deny::opaque(status, log_detail, public, Reason::NotAdmitted)
    };
    let parsed = reqwest::Url::parse(&url).map_err(|e| {
        refuse(
            StatusCode::BAD_REQUEST,
            format!("entry '{}': upstream URL does not parse: {e}", entry.id),
            "request malformed",
        )
    })?;
    if parsed.scheme() != "https"
        || parsed.host_str() != Some(target.host.as_str())
        || parsed.port_or_known_default() != Some(target.port)
    {
        return Err(refuse(
            StatusCode::FORBIDDEN,
            format!(
                "entry '{}': parsed upstream URL does not match the validated destination",
                entry.id
            ),
            "destination not allowed",
        ));
    }
    let mut normalised = parsed.path().to_string();
    if let Some(q) = parsed.query() {
        normalised.push('?');
        normalised.push_str(q);
    }
    Ok(normalised)
}

/// The step that replaces the old dial: resolve through the egress's lookup and filter with THIS entry's
/// `allow_private_cidrs`. A failed lookup is a 502 `error`; a fully refused answer is the 403 `denied` and does not
/// move `dns_denied` (only the static variant does).
async fn resolve(
    ctx: &DecisionCtx<'_>,
    entry: &CatalogEntry,
    actor: &Option<Actor>,
    target: &Target,
) -> Result<Vec<std::net::SocketAddr>, Deny> {
    let Destination::Public { public } = &entry.destination else {
        return Err(Deny::text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error",
            Reason::UpstreamError,
        ));
    };
    let policy = AddressPolicy::PublicHttp {
        allow_private: &public.allow_private_cidrs,
    };
    let host = target.host.as_str();
    match check(ctx, policy, host, target.port).await {
        Ok(dial) => Ok(dial),
        Err(AddrRefusal::Resolution(e)) => {
            public_audit_line(
                Actor::who(actor),
                &entry.id,
                host,
                Some(target.port),
                PublicDecision::Error,
                None,
                Some(Reason::DnsFailed),
            );
            Err(Deny::opaque(
                StatusCode::BAD_GATEWAY,
                format!(
                    "entry '{}': upstream request failed: dns error: {e}",
                    entry.id
                ),
                "upstream request failed",
                Reason::DnsFailed,
            ))
        }
        Err(AddrRefusal::Denied { not_ipv4, .. }) => {
            let reason = if not_ipv4 {
                Reason::NotIpv4
            } else {
                Reason::DenyList
            };
            public_audit_line(
                Actor::who(actor),
                &entry.id,
                host,
                Some(target.port),
                PublicDecision::Denied,
                None,
                Some(reason),
            );
            Err(Deny::opaque(
                StatusCode::FORBIDDEN,
                format!("entry '{}': every address for {host} was denied", entry.id),
                "destination not allowed",
                reason,
            ))
        }
    }
}

#[cfg(test)]
#[path = "public_tests.rs"]
mod tests;
