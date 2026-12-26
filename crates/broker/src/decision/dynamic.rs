//! Dynamic service requests (`/s/<uuid>[/<rest>]`): token, the descriptor the token carries, the path checks, the URL
//! re-check, header removal, the JSON pre-check, the secret read and binding, stamping, then resolve and filter where
//! the old handler dialled. Every step answers the status, body and audit line the handler always did.

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use uuid::Uuid;

use super::address::{check, AddrRefusal, AddressPolicy, DialFilter};
use super::headers::{removal_list, remove_method_overrides};
use super::job::{job_gate, JobRef};
use super::path::header_changes;
use super::scope::{gate_dynamic, refuse_dynamic, Admit, DynamicIds, Layer, ScopeView};
use super::stamp::{stamp_dynamic, StampError};
use super::{
    Allow, AuditCtx, DecisionCtx, Deny, DynamicAudit, Mode, RequestMeta, Route, Scheme,
    TimeoutClass, Verdict,
};
use crate::dynamic::{
    audit, binding_ok, check_descriptor, join_upstream_path, split_dynamic_path, Authorized,
    DescriptorRefusal, DynamicEgress, CODE_BINDING_MISMATCH, CODE_DESTINATION_DENIED,
    CODE_SECRET_MISSING, CODE_SECRET_STORE_UNAVAILABLE, MAX_SVC_ON_VERIFY,
};
use crate::egress_report::{Actor, Reason, Who};
use crate::proxy::has_dotdot_segment;
use crate::secrets::SecretError;
use crate::token::{Claims, ServicePosition, SvcDescriptor};

/// Decides a request whose path is under `/s/`.
pub(crate) async fn decide_dynamic(ctx: &DecisionCtx<'_>, meta: &RequestMeta) -> Verdict {
    match run(ctx, meta).await {
        Ok(allow) => Verdict::Allow(Box::new(allow)),
        Err(deny) => Verdict::Deny(deny),
    }
}

/// The service a request names, with what every audit line of this request prints.
struct Svc<'a> {
    claims: &'a Claims,
    desc: &'a SvcDescriptor,
    dest: String,
}

impl Svc<'_> {
    fn audit(&self, decision: &str, reason: Reason) {
        let owner = self.desc.owner;
        audit(
            self.claims,
            self.desc.id,
            owner,
            &self.dest,
            decision,
            Some(reason),
        );
    }

    fn denied(&self, reason: Reason) {
        self.audit("denied", reason);
    }
}

fn not_found() -> Deny {
    Deny::text(
        StatusCode::NOT_FOUND,
        "no catalog entry for this path",
        Reason::NotAdmitted,
    )
}

/// The refusal with a machine-readable code: the log line carries `code=` like the handler's always did.
fn coded(
    status: StatusCode,
    code: &'static str,
    detail: impl std::fmt::Display,
    reason: Reason,
) -> Deny {
    let text = match code {
        CODE_SECRET_MISSING => "secret missing",
        CODE_BINDING_MISMATCH => "secret binding mismatch",
        CODE_SECRET_STORE_UNAVAILABLE => "secret store unavailable",
        CODE_DESTINATION_DENIED => "destination not allowed",
        _ => "refused",
    };
    Deny::coded(status, code, text, format!("{detail} code={code}"), reason)
}

/// What stamping produced besides the headers.
struct Stamped {
    set_headers: Vec<(axum::http::HeaderName, axum::http::HeaderValue)>,
    remove_headers: Vec<axum::http::HeaderName>,
    body: Option<Bytes>,
    path_and_query: String,
}

async fn run(ctx: &DecisionCtx<'_>, meta: &RequestMeta) -> Result<Allow, Deny> {
    let dynamic = ctx.0.dynamic.as_ref().ok_or_else(not_found)?;
    let path = meta.target.split('?').next().unwrap_or("");
    let query = meta.target.split_once('?').map(|(_, q)| q);
    let (svc_id, rest) = split_dynamic_path(path).ok_or_else(not_found)?;
    let (claims, job) = authenticate(ctx, meta, svc_id).await?;
    let desc = find_descriptor(&claims, svc_id)?;
    let svc = Svc {
        claims: &claims,
        desc,
        dest: format!("{}:{}", desc.host, desc.port),
    };
    let authorized = authorize(&svc, dynamic)?;
    let url = checked_url(&svc, rest, query)?;
    // The scope's name, port and path rules (and hygiene on the raw forwarded path) run before the secret is read and
    // before anything resolves; the admitted canonical host is the one resolved.
    let view = ScopeView::of(&claims);
    let gate = gate_dynamic(
        &view,
        &meta.method,
        &join_upstream_path(&desc.path_prefix, rest),
        url.path(),
        &desc.host,
        desc.port,
        Who::of(&claims),
        &format!("svc:{}", desc.id),
        DynamicIds {
            pri: &claims.pri,
            owner: desc.owner,
        },
    )?;
    let mut remove_headers = removal_list(&meta.headers, Mode::Path);
    if gate.rules_apply {
        remove_method_overrides(&meta.headers, &mut remove_headers);
    }
    let mut scratch = meta.headers.clone();
    for name in &remove_headers {
        scratch.remove(name);
    }
    json_precheck(&svc, &scratch, meta.body.as_deref())?;
    let stamped = if needs_body(&desc.position) && meta.body.is_none() {
        None
    } else {
        let secret = read_secret(ctx, &svc, &authorized).await?;
        Some(stamp(
            &svc,
            meta,
            url,
            remove_headers.clone(),
            scratch,
            &secret,
        )?)
    };
    let needs_body = stamped.is_none();
    let stamped = stamped.unwrap_or_else(|| Stamped {
        set_headers: Vec::new(),
        remove_headers,
        body: None,
        path_and_query: String::new(),
    });
    let dial = if needs_body {
        Vec::new()
    } else {
        resolve(&svc, dynamic, ctx, &gate.admit, meta.method.as_str()).await?
    };
    Ok(allow(&svc, &claims, stamped, dial, needs_body, job))
}

fn allow(
    svc: &Svc<'_>,
    claims: &Claims,
    stamped: Stamped,
    dial: Vec<std::net::SocketAddr>,
    needs_body: bool,
    job: Option<JobRef>,
) -> Allow {
    let actor = Some(Actor::of(claims));
    Allow {
        route: Route::Dynamic,
        entry_id: format!("svc:{}", svc.desc.id),
        audit: AuditCtx {
            who: actor.clone(),
            entry_label: crate::metrics::ENTRY_DYNAMIC.to_string(),
            dest: svc.dest.clone(),
            kind: "dynamic".to_string(),
            dynamic: Some(DynamicAudit {
                svc: svc.desc.id,
                owner: svc.desc.owner,
                pri: claims.pri.clone(),
            }),
        },
        actor,
        dial,
        scheme: Scheme::Tls,
        authority: svc.dest.clone(),
        path_and_query: stamped.path_and_query,
        set_headers: stamped.set_headers,
        remove_headers: stamped.remove_headers,
        body: stamped.body,
        needs_body,
        cap: None,
        timeout: TimeoutClass::Public,
        job,
    }
}

/// Whether the position reads or rewrites the request body, which must then be present before the secret is read.
fn needs_body(position: &ServicePosition) -> bool {
    matches!(
        position,
        ServicePosition::Body { .. } | ServicePosition::JsonBody { .. }
    )
}

/// Token verification: a missing or invalid token is the plain 401 (no audit line, as ever); a verified Job token then
/// passes the job gate, whose refusal is audited with `dest=-`.
async fn authenticate(
    ctx: &DecisionCtx<'_>,
    meta: &RequestMeta,
    svc_id: Uuid,
) -> Result<(Claims, Option<JobRef>), Deny> {
    let token = meta
        .headers
        .get(kubeclaw_proto::TOKEN_HEADER)
        .and_then(|v| v.to_str().ok());
    let Some(token) = token else {
        return Err(Deny::text(
            StatusCode::UNAUTHORIZED,
            "missing capability token",
            Reason::NoCredential,
        ));
    };
    let claims = ctx.0.keyring.verify(token).map_err(|e| {
        crate::metrics::token_rejected(&e);
        Deny::opaque(
            StatusCode::UNAUTHORIZED,
            format!("dynamic service {svc_id}: token verification failed: {e}"),
            "invalid token",
            Reason::InvalidToken,
        )
    })?;
    match job_gate(ctx, &claims, meta.peer, crate::metrics::ENTRY_DYNAMIC).await {
        Ok(job) => Ok((claims, job)),
        Err(deny) => {
            audit(&claims, svc_id, None, "-", "denied", Some(deny.reason));
            // `dest=-` is not a destination the reporter takes; the refusal of a verified Job is reported all the same.
            crate::egress_report::report(
                &format!("svc:{svc_id}"),
                super::path::UNKNOWN_DEST,
                deny.reason,
                Who::of(&claims),
            );
            Err(deny)
        }
    }
}

/// The descriptor the token carries for `svc_id`. A refusal is audited with `dest=-` and no owner.
fn find_descriptor(claims: &Claims, svc_id: Uuid) -> Result<&SvcDescriptor, Deny> {
    let refuse = |detail: String| {
        audit(
            claims,
            svc_id,
            None,
            "-",
            "denied",
            Some(Reason::NotAdmitted),
        );
        Deny::opaque(
            StatusCode::FORBIDDEN,
            detail,
            "service not authorized",
            Reason::NotAdmitted,
        )
    };
    if claims.svc.len() > MAX_SVC_ON_VERIFY {
        return Err(refuse(format!(
            "dynamic service {svc_id}: token carries {} descriptors (maximum {MAX_SVC_ON_VERIFY})",
            claims.svc.len()
        )));
    }
    claims.svc.iter().find(|d| d.id == svc_id).ok_or_else(|| {
        refuse(format!(
            "token does not carry a descriptor for service {svc_id}"
        ))
    })
}

/// The descriptor checks (shape, boundary policy, owner, key): what the secret locator and binding derive from.
fn authorize(svc: &Svc<'_>, dynamic: &DynamicEgress) -> Result<Authorized, Deny> {
    let desc = svc.desc;
    check_descriptor(desc, &svc.claims.pri, dynamic.policy()).map_err(|refusal| {
        let reason = if refusal == DescriptorRefusal::IpLiteralHost {
            Reason::DenyList
        } else {
            Reason::NotAdmitted
        };
        svc.denied(reason);
        let detail = format!(
            "dynamic service {}: descriptor refused: {refusal:?}",
            desc.id
        );
        match refusal.code() {
            Some(code) => coded(StatusCode::FORBIDDEN, code, detail, reason),
            None => Deny::opaque(
                StatusCode::FORBIDDEN,
                detail,
                "service not authorized",
                reason,
            ),
        }
    })
}

/// The path checks and the URL re-check. The forwarded path is never percent-decoded: traversal is rejected on the
/// decoded form, and a raw backslash (the `url` crate treats it as `/`). The parsed URL must still name exactly the
/// descriptor's scheme, host and port.
fn checked_url(svc: &Svc<'_>, rest: &str, query: Option<&str>) -> Result<reqwest::Url, Deny> {
    let desc = svc.desc;
    if has_dotdot_segment(rest) || rest.contains('\\') {
        svc.denied(Reason::NotAdmitted);
        return Err(Deny::text(
            StatusCode::BAD_REQUEST,
            "path traversal is not allowed",
            Reason::NotAdmitted,
        ));
    }
    let mut url = format!(
        "https://{}:{}{}",
        desc.host,
        desc.port,
        join_upstream_path(&desc.path_prefix, rest)
    );
    if let Some(query) = query {
        url.push('?');
        url.push_str(query);
    }
    let parsed = reqwest::Url::parse(&url).map_err(|e| {
        svc.denied(Reason::NotAdmitted);
        Deny::opaque(
            StatusCode::BAD_REQUEST,
            format!(
                "dynamic service {}: upstream URL does not parse: {e}",
                desc.id
            ),
            "request malformed",
            Reason::NotAdmitted,
        )
    })?;
    if parsed.scheme() != "https"
        || parsed.host_str() != Some(desc.host.as_str())
        || parsed.port_or_known_default() != Some(desc.port)
    {
        svc.denied(Reason::NotAdmitted);
        return Err(coded(
            StatusCode::FORBIDDEN,
            CODE_DESTINATION_DENIED,
            format!(
                "dynamic service {}: parsed upstream URL does not match the descriptor",
                desc.id
            ),
            Reason::NotAdmitted,
        ));
    }
    Ok(parsed)
}

/// Refuses a malformed `json_body` request before the secret store is read (same discipline as the static path).
fn json_precheck(svc: &Svc<'_>, headers: &HeaderMap, body: Option<&[u8]>) -> Result<(), Deny> {
    if !matches!(svc.desc.position, ServicePosition::JsonBody { .. }) {
        return Ok(());
    }
    let Some(body) = body else {
        return Ok(());
    };
    if crate::position::check_json_request(headers, body).is_ok() {
        return Ok(());
    }
    svc.denied(Reason::NotAdmitted);
    Err(Deny::opaque(
        StatusCode::BAD_REQUEST,
        format!(
            "dynamic service {}: request body is not a JSON object",
            svc.desc.id
        ),
        "request malformed",
        Reason::NotAdmitted,
    ))
}

/// Reads the secret and checks its binding. The value stays in the store's zeroizing type.
async fn read_secret(
    ctx: &DecisionCtx<'_>,
    svc: &Svc<'_>,
    authorized: &Authorized,
) -> Result<crate::secrets::StoredSecret, Deny> {
    let id = svc.desc.id;
    let stored = match ctx.0.secrets.get(&authorized.locator).await {
        Ok(s) => s,
        Err(e) => {
            svc.denied(Reason::NoCredential);
            return Err(secret_refusal(id, e));
        }
    };
    if !binding_ok(
        authorized.required_binding.as_ref(),
        stored.binding.as_ref(),
    ) {
        svc.denied(Reason::NoCredential);
        return Err(coded(
            StatusCode::FORBIDDEN,
            CODE_BINDING_MISMATCH,
            format!("dynamic service {id}: stored binding does not match the descriptor"),
            Reason::NoCredential,
        ));
    }
    Ok(stored)
}

fn secret_refusal(id: Uuid, e: SecretError) -> Deny {
    match e {
        SecretError::NotFound => coded(
            StatusCode::FAILED_DEPENDENCY,
            CODE_SECRET_MISSING,
            format!("dynamic service {id}: secret not found"),
            Reason::NoCredential,
        ),
        SecretError::Denied => Deny::opaque(
            StatusCode::FORBIDDEN,
            format!("dynamic service {id}: secret store refused the locator"),
            "service not authorized",
            Reason::NoCredential,
        ),
        SecretError::Unavailable(detail) => coded(
            StatusCode::SERVICE_UNAVAILABLE,
            CODE_SECRET_STORE_UNAVAILABLE,
            format!("dynamic service {id}: secret store unavailable: {detail}"),
            Reason::NoCredential,
        ),
    }
}

/// Stamps the credential into the working copy of the headers, query and body and reports the differences. The path
/// and query to send come from the (stamped) URL.
fn stamp(
    svc: &Svc<'_>,
    meta: &RequestMeta,
    mut url: reqwest::Url,
    mut remove_headers: Vec<axum::http::HeaderName>,
    mut scratch: HeaderMap,
    secret: &crate::secrets::StoredSecret,
) -> Result<Stamped, Deny> {
    let before = scratch.clone();
    let mut query: Option<String> = url.query().map(str::to_owned);
    let mut body = meta.body.clone().unwrap_or_default();
    let id = svc.desc.id;
    if let Err(e) = stamp_dynamic(
        &svc.desc.position,
        &secret.value,
        &mut query,
        &mut body,
        &mut scratch,
    ) {
        svc.denied(Reason::NoCredential);
        return Err(match e {
            StampError::Secret(why) => Deny::opaque(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("dynamic service {id}: {why}"),
                "secret unavailable",
                Reason::NoCredential,
            ),
            StampError::Malformed(why) => Deny::opaque(
                StatusCode::BAD_REQUEST,
                format!("dynamic service {id}: {why}"),
                "request malformed",
                Reason::NoCredential,
            ),
        });
    }
    // The query is part of the URL the upstream sees: use the stamped one. Setting it cannot move the authority.
    url.set_query(query.as_deref());
    let mut path_and_query = url.path().to_string();
    if let Some(q) = url.query() {
        path_and_query.push('?');
        path_and_query.push_str(q);
    }
    let (set_headers, removed) = header_changes(&before, &scratch);
    remove_headers.extend(removed);
    let original = meta.body.as_deref().unwrap_or(&[]);
    let changed = body.as_ref() != original;
    Ok(Stamped {
        set_headers,
        remove_headers,
        body: changed.then_some(body),
        path_and_query,
    })
}

/// The step that replaces the old dial: resolve through the dynamic egress's lookup and filter with the service
/// policy's `allow_private_cidrs`. A failed lookup is a 502 `error`; a fully refused answer is the coded 403 `denied`
/// and does not move `dns_denied` (only the static variant does).
async fn resolve(
    svc: &Svc<'_>,
    dynamic: &DynamicEgress,
    ctx: &DecisionCtx<'_>,
    admit: &Admit<'_>,
    method: &str,
) -> Result<Vec<std::net::SocketAddr>, Deny> {
    let desc = svc.desc;
    let policy = AddressPolicy::DynamicHttp {
        allow_private: dynamic.allow_private(),
    };
    // The canonical host the scope admitted is the one resolved (unscoped: the descriptor's host as it was), and the
    // filter leaves exactly the list that may be dialled.
    let filter = DialFilter::Scope(admit);
    match check(ctx, policy, admit.host(), admit.port(), &filter).await {
        Ok(dial) => Ok(dial),
        Err(AddrRefusal::Resolution(e)) => {
            svc.audit("error", Reason::DnsFailed);
            Err(Deny::opaque(
                StatusCode::BAD_GATEWAY,
                format!(
                    "dynamic service {}: upstream request failed: dns error: {e}",
                    desc.id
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
            svc.denied(reason);
            Err(coded(
                StatusCode::FORBIDDEN,
                CODE_DESTINATION_DENIED,
                format!(
                    "dynamic service {}: every address for {} was denied",
                    desc.id, desc.host
                ),
                reason,
            ))
        }
        Err(AddrRefusal::Scope(refusal)) => Err(refuse_dynamic(
            Who::of(svc.claims),
            &format!("svc:{}", desc.id),
            DynamicIds {
                pri: &svc.claims.pri,
                owner: desc.owner,
            },
            &svc.dest,
            &refusal,
            Layer::Scope,
            method,
        )),
    }
}

#[cfg(test)]
#[path = "dynamic_tests.rs"]
mod tests;
