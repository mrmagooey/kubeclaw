//! Dynamic services (docs/specs/2026-10-10-v2-secret-backends.md §4.3, §4.4).
//!
//! A request to `/s/<uuid>[/<rest>]` is authorised ONLY by a coordinator-signed
//! `SvcDescriptor` inside the verified broker token. The broker keeps no
//! registry of services; it re-checks, on every request, everything that makes
//! the descriptor safe to act on:
//!
//! * ownership: a user-owned descriptor must belong to the token's `pri`
//!   (P4), its secret must be the Managed key equal to the service id, and an
//!   External secret on a user-owned descriptor is refused;
//! * boundary: user-owned descriptors require the boundary policy to be
//!   present and to admit host and port (P10); no policy means no user
//!   services;
//! * binding: the stored user secret carries the host and port it was stored
//!   for, and must equal the descriptor's (P3);
//! * destination: the dynamic client resolves through [`DynamicResolver`],
//!   which discards every IPv6 / v4-mapped answer and every IPv4 in the
//!   dynamic deny-list (E6 list, `KUBECLAW_INTERNAL_RANGES`, the API server
//!   and ALL private/shared space except the operator's `allow_private_cidrs`)
//!   (P6); redirects are never followed and no proxy environment is honoured
//!   (E14, shared with the static path via `hardened_client_builder`).
//!
//! Nothing here logs, returns or audits a secret value. Refusals that carry a
//! machine-readable `code` (`secret_missing`, `binding_mismatch`,
//! `secret_store_unavailable`, `destination_denied`) are a small JSON body; all
//! other refusals are the broker's usual text/plain `opaque_error`.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use kubeclaw_proto::TOKEN_HEADER;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::catalog::{deny_list, ipv4_is_denied, Catalog};
use crate::connect::Resolver;
use crate::dns_filter::{is_resolver_denied, ResolverDenied};
use crate::proxy::{
    coded_refusal, escape_for_audit_line, has_dotdot_segment, opaque_error,
    relay_upstream_response, strip_hop_by_hop_and_ws_header_names, strip_inbound_auth_headers,
    AppState, LOG_LINES,
};
use crate::secrets::{parse_external_ref, HostBinding, SecretError, SecretLocator, SecretOwner};
use crate::service_policy::{is_dns_name, ServicePolicy};
use crate::token::{ServicePosition, SvcDescriptor, SvcSecret};

/// The first path segment of the dynamic route. A static catalog entry with
/// this id would be shadowed, so broker startup refuses one
/// ([`reject_reserved_catalog_ids`]).
pub const DYNAMIC_ROUTE_SEGMENT: &str = "s";

pub use crate::secrets::{
    CODE_BINDING_MISMATCH, CODE_DESTINATION_DENIED, CODE_SECRET_MISSING,
    CODE_SECRET_STORE_UNAVAILABLE,
};

/// A token carrying more descriptors than this is refused even though the
/// signer is trusted (mint-side refuses too).
const MAX_SVC_ON_VERIFY: usize = 16;

// ---------------------------------------------------------------------------
// Deny-list (P6)
// ---------------------------------------------------------------------------

const PRIVATE_SHARED_SPACE: [&str; 7] = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "198.18.0.0/15",
    "192.0.0.0/24",
    "240.0.0.0/4",
];

/// The private / shared / reserved space the dynamic deny-list adds on top of
/// the E6 list (spec §4.4). An operator can open a sub-block of it only via
/// the boundary policy's `allow_private_cidrs`.
pub fn private_shared_space() -> Vec<ipnet::Ipv4Net> {
    PRIVATE_SHARED_SPACE
        .iter()
        .map(|s| {
            s.parse::<ipnet::Ipv4Net>()
                .expect("PRIVATE_SHARED_SPACE entries are valid CIDRs")
        })
        .collect()
}

/// True if `addr` must not be dialed by a dynamic service. The static
/// deny-list (E6 list + `internal_ranges` + `api_server`) is checked FIRST and
/// cannot be widened by `allow_private`; only addresses that are merely
/// private/shared space can be re-allowed.
pub fn dynamic_ipv4_denied(
    addr: Ipv4Addr,
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<Ipv4Addr>,
    allow_private: &[ipnet::Ipv4Net],
) -> bool {
    if ipv4_is_denied(addr, internal_ranges, api_server) {
        return true;
    }
    if !private_shared_space().iter().any(|n| n.contains(&addr)) {
        return false;
    }
    !allow_private.iter().any(|n| n.contains(&addr))
}

/// The pure decision [`DynamicResolver`] delegates to. Every `SocketAddr::V6`
/// (AAAA, and `::ffff:a.b.c.d` v4-mapped) is discarded unconditionally; every
/// denied IPv4 is discarded. Returns the survivors and how many answers were
/// discarded.
pub fn filter_dynamic_addrs(
    addrs: Vec<SocketAddr>,
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<Ipv4Addr>,
    allow_private: &[ipnet::Ipv4Net],
) -> (Vec<SocketAddr>, usize) {
    let total = addrs.len();
    let survivors: Vec<SocketAddr> = addrs
        .into_iter()
        .filter(|addr| match addr {
            SocketAddr::V4(v4) => {
                !dynamic_ipv4_denied(*v4.ip(), internal_ranges, api_server, allow_private)
            }
            SocketAddr::V6(_) => false,
        })
        .collect();
    let discarded = total - survivors.len();
    (survivors, discarded)
}

/// Startup validation of the boundary policy's `allow_private_cidrs` (spec
/// §4.4): each CIDR must lie INSIDE one private/shared block, and must neither
/// contain nor be contained in any E6 range, `KUBECLAW_INTERNAL_RANGES` entry
/// or the API server address (bidirectional containment, as E6 does for
/// `Range` entries). The broker refuses to start otherwise.
pub fn validate_allow_private_cidrs(
    allow: &[ipnet::Ipv4Net],
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<Ipv4Addr>,
) -> anyhow::Result<()> {
    let private = private_shared_space();
    let denied = deny_list(internal_ranges, api_server);
    for a in allow {
        if !private.iter().any(|p| p.contains(a)) {
            anyhow::bail!(
                "allow_private_cidrs entry {a} is not inside private/shared space \
                 ({}); only a sub-block of those ranges can be opened",
                PRIVATE_SHARED_SPACE.join(", ")
            );
        }
        for d in &denied {
            if a.contains(d) || d.contains(a) {
                anyhow::bail!(
                    "allow_private_cidrs entry {a} overlaps non-overridable denied range {d} \
                     (E6 list, KUBECLAW_INTERNAL_RANGES or the API server) -- refusing to start"
                );
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Descriptor checks (P3, P4, P10)
// ---------------------------------------------------------------------------

/// Why a descriptor was refused. All variants answer 403 (the client never
/// learns which); `IpLiteralHost` additionally carries the
/// `destination_denied` code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DescriptorRefusal {
    UserServicesDisabled,
    PrincipalMissing,
    OwnerMismatch,
    ExternalOnUserOwned,
    KeyNotServiceId,
    UnparseableExternalRef,
    InvalidSecretKey,
    HostNotAdmitted,
    PortNotAdmitted,
    BadHost,
    IpLiteralHost,
    BadPort,
    BadPathPrefix,
    BadPosition,
}

impl DescriptorRefusal {
    pub(crate) fn code(self) -> Option<&'static str> {
        match self {
            DescriptorRefusal::IpLiteralHost => Some(CODE_DESTINATION_DENIED),
            _ => None,
        }
    }
}

/// What a descriptor that passed [`check_descriptor`] resolves to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Authorized {
    /// Built by the broker from the verified claims, never from client input.
    pub locator: SecretLocator,
    /// `Some` for user secrets: the host/port the stored secret must be bound to.
    pub required_binding: Option<HostBinding>,
}

/// DNS-name syntax for a dynamic destination: an IP literal is `IpLiteralHost`; anything else must pass the one
/// shared host rule `service_policy::is_dns_name` (>= 2 lowercase LDH labels, last label starts with a letter). The
/// last rule is what stops the `url` crate from reading `2130706433`, `0x7f.1` or `127.1` as an IPv4 literal (hyper
/// skips the DNS resolver for literals, which would bypass the deny-list).
pub(crate) fn validate_host(host: &str) -> Result<(), DescriptorRefusal> {
    if host.parse::<IpAddr>().is_ok() {
        return Err(DescriptorRefusal::IpLiteralHost);
    }
    if is_dns_name(host) {
        Ok(())
    } else {
        Err(DescriptorRefusal::BadHost)
    }
}

/// `""` or `/...` with printable ASCII only, no `?`, `#`, `\`, no `..` segment
/// (decoded). A trailing `/` is allowed and trimmed by [`join_upstream_path`].
pub(crate) fn validate_path_prefix(p: &str) -> Result<(), DescriptorRefusal> {
    if p.is_empty() {
        return Ok(());
    }
    let ok = p.len() <= 1024
        && p.starts_with('/')
        && p.bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && b != b'?' && b != b'#' && b != b'\\')
        && !has_dotdot_segment(p);
    if ok {
        Ok(())
    } else {
        Err(DescriptorRefusal::BadPathPrefix)
    }
}

const FORBIDDEN_AUTH_HEADERS: [&str; 9] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "upgrade",
    "te",
    "trailer",
    "keep-alive",
    "cookie",
];

/// True if `name` may carry a stamped credential (spec §5.4): a valid HTTP
/// token that is not `host`, `content-length`, `transfer-encoding`,
/// `connection`, `upgrade`, `te`, `trailer`, `keep-alive`, `cookie`,
/// `proxy-*` or `x-kubeclaw-*`. Case-insensitive.
pub fn header_name_allowed_for_auth(name: &str) -> bool {
    let Ok(parsed) = HeaderName::from_bytes(name.as_bytes()) else {
        return false;
    };
    let lower = parsed.as_str();
    !(FORBIDDEN_AUTH_HEADERS.contains(&lower)
        || lower.starts_with("proxy-")
        || lower.starts_with("x-kubeclaw-"))
}

pub(crate) fn validate_position(p: &ServicePosition) -> Result<(), DescriptorRefusal> {
    let ok = match p {
        ServicePosition::Bearer => true,
        ServicePosition::Header { name } => header_name_allowed_for_auth(name),
        ServicePosition::Basic { username } => {
            !username.is_empty()
                && username.len() <= 256
                && !username.contains(':')
                && !username.chars().any(char::is_control)
        }
        ServicePosition::Body { field } => !field.is_empty() && field.len() <= 128,
    };
    if ok {
        Ok(())
    } else {
        Err(DescriptorRefusal::BadPosition)
    }
}

/// Boundary policy gate for a user-owned descriptor (P10). An absent policy
/// refuses everything.
fn boundary_admits(
    policy: Option<&ServicePolicy>,
    host: &str,
    port: u16,
) -> Result<(), DescriptorRefusal> {
    let Some(policy) = policy else {
        return Err(DescriptorRefusal::UserServicesDisabled);
    };
    if !policy.admits_host(host) {
        return Err(DescriptorRefusal::HostNotAdmitted);
    }
    if !policy.admits_port(port) {
        return Err(DescriptorRefusal::PortNotAdmitted);
    }
    Ok(())
}

/// True when a stored secret's binding satisfies the descriptor. A user secret
/// (`required` is `Some`) must carry exactly the descriptor's host and port; a
/// secret stored without a binding never matches (P3).
pub(crate) fn binding_ok(required: Option<&HostBinding>, stored: Option<&HostBinding>) -> bool {
    required.is_none() || stored == required
}

/// Everything the broker verifies about a descriptor before touching the
/// secret store. `pri` is the token's verified principal claim.
pub(crate) fn check_descriptor(
    desc: &SvcDescriptor,
    pri: &str,
    policy: Option<&ServicePolicy>,
) -> Result<Authorized, DescriptorRefusal> {
    validate_host(&desc.host)?;
    if desc.port == 0 {
        return Err(DescriptorRefusal::BadPort);
    }
    validate_path_prefix(&desc.path_prefix)?;
    validate_position(&desc.position)?;

    match desc.owner {
        Some(owner) => {
            // R-C: the boundary policy applies to user-owned services only; an operator `per_user` template
            // (`template == true`) skips it. Everything else below applies to templates too.
            if !desc.template {
                boundary_admits(policy, &desc.host, desc.port)?;
            }
            // Compare PARSED uuids, never strings (case / hyphenation must not matter or differ).
            let pri_id = Uuid::parse_str(pri).map_err(|_| DescriptorRefusal::PrincipalMissing)?;
            if pri_id != owner {
                return Err(DescriptorRefusal::OwnerMismatch);
            }
            let key = match &desc.secret {
                SvcSecret::Managed { key } => key,
                SvcSecret::External { .. } => return Err(DescriptorRefusal::ExternalOnUserOwned),
            };
            if *key != desc.id.to_string() {
                return Err(DescriptorRefusal::KeyNotServiceId);
            }
            Ok(Authorized {
                locator: SecretLocator::Managed {
                    owner: SecretOwner::User(owner),
                    key: key.clone(),
                },
                required_binding: Some(HostBinding {
                    host: desc.host.clone(),
                    port: desc.port,
                }),
            })
        }
        None => {
            let locator = match &desc.secret {
                SvcSecret::Managed { key } => {
                    if key.is_empty() || key.len() > 255 || key.chars().any(char::is_control) {
                        return Err(DescriptorRefusal::InvalidSecretKey);
                    }
                    SecretLocator::Managed {
                        owner: SecretOwner::Shared,
                        key: key.clone(),
                    }
                }
                SvcSecret::External { r#ref } => SecretLocator::External(
                    parse_external_ref(r#ref)
                        .map_err(|_| DescriptorRefusal::UnparseableExternalRef)?,
                ),
            };
            Ok(Authorized {
                locator,
                required_binding: None,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Stamping
// ---------------------------------------------------------------------------

fn sensitive_value(s: &str) -> Result<HeaderValue, &'static str> {
    let mut v = HeaderValue::from_str(s).map_err(|_| "secret is not a valid header value")?;
    v.set_sensitive(true);
    Ok(v)
}

/// Stamps the credential per the descriptor's position. Any client-supplied
/// value for the stamped header/field has already been or is removed here
/// (`Authorization` and `Host` were stripped by
/// `strip_inbound_auth_headers` before this runs).
pub(crate) fn stamp_dynamic(
    position: &ServicePosition,
    secret: &str,
    body: &mut Bytes,
    headers: &mut HeaderMap,
) -> Result<(), &'static str> {
    match position {
        ServicePosition::Bearer => {
            let v = Zeroizing::new(format!("Bearer {secret}"));
            headers.insert(header::AUTHORIZATION, sensitive_value(&v)?);
        }
        ServicePosition::Header { name } => {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| "descriptor header name is invalid")?;
            headers.remove(&name);
            headers.insert(name, sensitive_value(secret)?);
        }
        ServicePosition::Basic { username } => {
            let raw = Zeroizing::new(format!("{username}:{secret}"));
            let encoded =
                Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(raw.as_bytes()));
            let v = Zeroizing::new(format!("Basic {}", encoded.as_str()));
            headers.insert(header::AUTHORIZATION, sensitive_value(&v)?);
        }
        ServicePosition::Body { field } => {
            // Discard any caller-supplied value for the field, then insert the
            // real secret and re-encode (same discipline as the static path).
            let mut pairs: Vec<(String, String)> = form_urlencoded::parse(body)
                .into_owned()
                .filter(|(k, _)| k != field)
                .collect();
            pairs.push((field.clone(), secret.to_string()));
            let encoded = form_urlencoded::Serializer::new(String::new())
                .extend_pairs(&pairs)
                .finish();
            *body = Bytes::from(encoded);
            headers.remove(header::CONTENT_LENGTH);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// True for a request path that belongs to the dynamic route.
pub fn is_dynamic_path(path: &str) -> bool {
    path.starts_with("/s/")
}

/// `/s/<uuid>` or `/s/<uuid>/<rest...>` -> `(uuid, rest)` where `rest` is `""`
/// or starts with `/`. The path is NOT percent-decoded.
pub(crate) fn split_dynamic_path(path: &str) -> Option<(Uuid, &str)> {
    let tail = path.strip_prefix("/s/")?;
    let id_len = tail.find('/').unwrap_or(tail.len());
    let id = Uuid::parse_str(&tail[..id_len]).ok()?;
    Some((id, &tail[id_len..]))
}

/// `<path_prefix>/<rest>` with the prefix's trailing `/` trimmed, so the URL
/// never contains `//` where the prefix meets the rest.
pub(crate) fn join_upstream_path(path_prefix: &str, rest: &str) -> String {
    let prefix = path_prefix.trim_end_matches('/');
    if rest.is_empty() {
        format!("{prefix}/")
    } else {
        format!("{prefix}{rest}")
    }
}

// ---------------------------------------------------------------------------
// Logging helpers (no secret value ever reaches them)
// ---------------------------------------------------------------------------

fn log_line(line: String) {
    if let Some(sink) = LOG_LINES.get() {
        sink.lock().unwrap().push(line.clone());
    }
    eprintln!("{line}");
}

/// One audit line per dynamic request that reached descriptor resolution:
/// principal (`sub`), the token's `pri`, service id, owner, destination and
/// the decision. Never a value, never a token.
pub(crate) fn dynamic_audit_text(
    sub: &str,
    pri: &str,
    svc: Uuid,
    owner: Option<Uuid>,
    dest: &str,
    decision: &str,
) -> String {
    let owner = owner.map_or_else(|| "-".to_string(), |u| u.to_string());
    let pri = if pri.is_empty() { "-" } else { pri };
    format!(
        "kubeclaw-broker: audit principal={} pri={} entry=svc:{svc} owner={owner} dest={} decision={decision}",
        escape_for_audit_line(sub),
        escape_for_audit_line(pri),
        escape_for_audit_line(dest),
    )
}

/// A refusal with a machine-readable code (R-D): the shared `proxy::coded_refusal` JSON body
/// `{"error":"<fixed text>","code":"<code>"}`. `log_detail` goes to the server log only.
pub(crate) fn coded(
    status: StatusCode,
    code: &'static str,
    log_detail: impl std::fmt::Display,
) -> Response {
    log_line(format!("kubeclaw-broker: {log_detail} code={code}"));
    let message = match code {
        CODE_SECRET_MISSING => "secret missing",
        CODE_BINDING_MISMATCH => "secret binding mismatch",
        CODE_SECRET_STORE_UNAVAILABLE => "secret store unavailable",
        CODE_DESTINATION_DENIED => "destination not allowed",
        _ => "refused",
    };
    coded_refusal(status, code, message)
}

// ---------------------------------------------------------------------------
// Startup helpers
// ---------------------------------------------------------------------------

/// `Ok(None)` when `name` is unset, `Ok(Some)` when set and valid UTF-8, an
/// error when set to non-UTF-8 (never silently treated as unset).
pub fn env_opt(name: &str) -> anyhow::Result<Option<String>> {
    match std::env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => anyhow::bail!("{name}: {e}"),
    }
}

/// Loads the boundary policy if its file exists. An unset path or a file that
/// does not exist (an optional ConfigMap that was not created) means user
/// services are disabled; a file that exists but cannot be read or parsed is
/// a startup error (a malformed boundary must stop the broker, not silently
/// disable it).
pub fn load_policy_if_present(path: Option<&Path>) -> anyhow::Result<Option<ServicePolicy>> {
    let Some(path) = path else {
        return Ok(None);
    };
    match std::fs::metadata(path) {
        Ok(_) => ServicePolicy::load(path).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => anyhow::bail!("statting service policy {}: {e}", path.display()),
    }
}

/// `KUBECLAW_INTERNAL_RANGES` must be set when the secret backend is anything
/// but `file` (an unknown backend name counts as "not file") or the boundary
/// policy is present.
pub fn require_internal_ranges(
    secret_backend: &str,
    policy_present: bool,
    internal_ranges_empty: bool,
) -> anyhow::Result<()> {
    if internal_ranges_empty && (secret_backend != "file" || policy_present) {
        anyhow::bail!(
            "KUBECLAW_INTERNAL_RANGES is required when KUBECLAW_SECRET_BACKEND is not \"file\" \
             (got \"{secret_backend}\") or a service boundary policy is present \
             (policy present: {policy_present}) -- refusing to start without a declared cluster \
             range to protect"
        );
    }
    Ok(())
}

/// The static catalog id `s` would be shadowed by the dynamic route.
pub fn reject_reserved_catalog_ids(catalog: &Catalog) -> anyhow::Result<()> {
    if catalog
        .entries
        .iter()
        .any(|e| e.id == DYNAMIC_ROUTE_SEGMENT)
    {
        anyhow::bail!(
            "catalog entry id \"{DYNAMIC_ROUTE_SEGMENT}\" is reserved for dynamic services \
             (/{DYNAMIC_ROUTE_SEGMENT}/<uuid>); rename the entry"
        );
    }
    Ok(())
}

/// The startup log line naming the effective boundary state.
pub fn describe_policy(policy: Option<&ServicePolicy>) -> String {
    match policy {
        None => "kubeclaw-broker: dynamic services: user-owned services DISABLED (no boundary policy present)"
            .to_string(),
        Some(p) => format!(
            "kubeclaw-broker: dynamic services: user-owned services ENABLED host_patterns={:?} ports={:?} allow_private_cidrs={:?}",
            p.host_patterns, p.ports, p.allow_private_cidrs
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token::{ServicePosition, SvcDescriptor, SvcSecret};

    fn net(s: &str) -> ipnet::Ipv4Net {
        s.parse().unwrap()
    }
    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }
    fn sa(s: &str) -> SocketAddr {
        SocketAddr::new(s.parse().unwrap(), 0)
    }
    fn internal() -> Vec<ipnet::Ipv4Net> {
        vec![net("10.244.0.0/16"), net("10.96.0.0/12")]
    }
    fn policy() -> ServicePolicy {
        ServicePolicy {
            host_patterns: vec!["*.acme.test".to_string(), "api.example.com".to_string()],
            ports: vec![443, 8443],
            max_services_per_user: 20,
            allow_private_cidrs: vec![],
        }
    }
    fn uid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }
    /// A well-formed user-owned descriptor for `owner`, id `id`.
    fn user_desc(owner: Uuid, id: Uuid) -> SvcDescriptor {
        SvcDescriptor {
            id,
            owner: Some(owner),
            host: "api.acme.test".to_string(),
            port: 443,
            path_prefix: String::new(),
            position: ServicePosition::Bearer,
            secret: SvcSecret::Managed {
                key: id.to_string(),
            },
            template: false,
        }
    }

    // ---- P6: dynamic deny-list --------------------------------------------

    #[test]
    fn p6_dynamic_deny_list_table() {
        let internal = internal();
        for denied in [
            "127.0.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "10.0.0.5",
            "10.96.5.5",
            "10.244.1.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.255",
            "198.18.0.1",
            "198.19.255.255",
            "192.0.0.8",
            "240.0.0.1",
        ] {
            assert!(
                dynamic_ipv4_denied(ip(denied), &internal, None, &[]),
                "{denied} must be denied"
            );
        }
        for allowed in [
            "8.8.8.8",
            "93.184.216.34",
            "172.32.0.1",
            "100.128.0.1",
            "198.20.0.1",
            "192.0.1.1",
            "11.0.0.1",
        ] {
            assert!(
                !dynamic_ipv4_denied(ip(allowed), &internal, None, &[]),
                "{allowed} must be allowed"
            );
        }
        // The API server address is denied wherever it sits.
        assert!(dynamic_ipv4_denied(
            ip("203.0.113.9"),
            &internal,
            Some(ip("203.0.113.9")),
            &[]
        ));
        assert!(!dynamic_ipv4_denied(
            ip("203.0.113.9"),
            &internal,
            None,
            &[]
        ));
    }

    #[test]
    fn p6_allow_private_only_opens_the_listed_cidr() {
        let allow = [net("192.168.58.7/32")];
        assert!(!dynamic_ipv4_denied(
            ip("192.168.58.7"),
            &internal(),
            None,
            &allow
        ));
        assert!(dynamic_ipv4_denied(
            ip("192.168.58.8"),
            &internal(),
            None,
            &allow
        ));
        assert!(dynamic_ipv4_denied(
            ip("10.0.0.5"),
            &internal(),
            None,
            &allow
        ));
    }

    #[test]
    fn p6_allow_private_cannot_override_non_overridable_ranges() {
        // Defence in depth: even if a bad allow list reached the resolver
        // (validate_allow_private_cidrs refuses it at startup), the E6 list,
        // the internal ranges and the API server still win.
        let allow = [
            net("127.0.0.0/8"),
            net("10.96.0.0/12"),
            net("169.254.0.0/16"),
        ];
        assert!(dynamic_ipv4_denied(
            ip("127.0.0.1"),
            &internal(),
            None,
            &allow
        ));
        assert!(dynamic_ipv4_denied(
            ip("10.96.5.5"),
            &internal(),
            None,
            &allow
        ));
        assert!(dynamic_ipv4_denied(
            ip("169.254.169.254"),
            &internal(),
            None,
            &allow
        ));
    }

    #[test]
    fn p6_filter_all_denied_leaves_nothing() {
        let (survivors, discarded) = filter_dynamic_addrs(
            vec![sa("10.96.5.5"), sa("127.0.0.1"), sa("192.168.1.1")],
            &internal(),
            None,
            &[],
        );
        assert!(survivors.is_empty());
        assert_eq!(discarded, 3);
    }

    #[test]
    fn p6_filter_mixed_keeps_only_the_public_address() {
        let (survivors, discarded) = filter_dynamic_addrs(
            vec![sa("10.96.5.5"), sa("93.184.216.34"), sa("100.64.0.9")],
            &internal(),
            None,
            &[],
        );
        assert_eq!(survivors, vec![sa("93.184.216.34")]);
        assert_eq!(discarded, 2);
    }

    #[test]
    fn p6_filter_aaaa_only_is_denied() {
        let (survivors, discarded) =
            filter_dynamic_addrs(vec![sa("2001:db8::1")], &internal(), None, &[]);
        assert!(survivors.is_empty());
        assert_eq!(discarded, 1);
    }

    #[test]
    fn p6_filter_v4_mapped_answer_is_denied() {
        // ::ffff:10.96.5.5 is a SocketAddr::V6; discarding every V6 answer
        // is what closes the v4-mapped bypass.
        let (survivors, discarded) = filter_dynamic_addrs(
            vec![sa("::ffff:10.96.5.5"), sa("::ffff:8.8.8.8")],
            &internal(),
            None,
            &[],
        );
        assert!(survivors.is_empty());
        assert_eq!(discarded, 2);
    }

    #[test]
    fn p6_filter_keeps_an_allow_listed_private_address() {
        let (survivors, _) = filter_dynamic_addrs(
            vec![sa("192.168.58.7"), sa("192.168.58.8")],
            &internal(),
            None,
            &[net("192.168.58.7/32")],
        );
        assert_eq!(survivors, vec![sa("192.168.58.7")]);
    }

    // ---- allow_private_cidrs startup validation ---------------------------

    #[test]
    fn allow_private_cidrs_inside_private_space_and_clear_of_deny_ranges_is_accepted() {
        validate_allow_private_cidrs(&[net("192.168.58.7/32")], &internal(), None).unwrap();
        validate_allow_private_cidrs(
            &[net("172.20.0.0/16"), net("100.64.5.0/24")],
            &internal(),
            None,
        )
        .unwrap();
        validate_allow_private_cidrs(&[], &internal(), None).unwrap();
    }

    #[test]
    fn allow_private_cidrs_refusals() {
        let internal = internal();
        for (bad, why) in [
            ("8.8.8.0/24", "public space"),
            ("192.0.0.0/8", "not inside any private/shared block"),
            ("10.0.0.0/8", "contains the internal ranges"),
            ("10.96.0.0/16", "inside an internal range"),
            ("10.244.1.0/24", "inside an internal range"),
            ("127.0.0.0/8", "loopback is not private space"),
            ("169.254.0.0/16", "link-local is not private space"),
        ] {
            assert!(
                validate_allow_private_cidrs(&[net(bad)], &internal, None).is_err(),
                "{bad} ({why}) must be refused"
            );
        }
        // API server address inside an otherwise-fine allow block.
        assert!(validate_allow_private_cidrs(
            &[net("192.168.58.0/24")],
            &internal,
            Some(ip("192.168.58.1"))
        )
        .is_err());
        // One bad entry among good ones fails the whole list.
        assert!(validate_allow_private_cidrs(
            &[net("192.168.58.7/32"), net("8.8.8.0/24")],
            &internal,
            None
        )
        .is_err());
    }

    // ---- descriptor checks: P4, P10 ---------------------------------------

    #[test]
    fn user_owned_descriptor_with_matching_principal_resolves_to_the_users_key() {
        let owner = uid(1);
        let id = uid(100);
        let got = check_descriptor(&user_desc(owner, id), &owner.to_string(), Some(&policy()))
            .expect("well-formed");
        assert_eq!(
            got.locator,
            SecretLocator::Managed {
                owner: SecretOwner::User(owner),
                key: id.to_string()
            }
        );
        assert_eq!(
            got.required_binding,
            Some(HostBinding {
                host: "api.acme.test".to_string(),
                port: 443
            })
        );
    }

    #[test]
    fn p4_owner_other_than_principal_is_refused() {
        let x = uid(1);
        let y = uid(2);
        let id = uid(100);
        assert_eq!(
            check_descriptor(&user_desc(y, id), &x.to_string(), Some(&policy())).unwrap_err(),
            DescriptorRefusal::OwnerMismatch
        );
    }

    #[test]
    fn p4_empty_or_unparseable_principal_is_refused() {
        let owner = uid(1);
        let id = uid(100);
        for pri in ["", "user:alice", "not-a-uuid"] {
            assert_eq!(
                check_descriptor(&user_desc(owner, id), pri, Some(&policy())).unwrap_err(),
                DescriptorRefusal::PrincipalMissing,
                "pri={pri:?}"
            );
        }
    }

    #[test]
    fn p4_external_secret_on_a_user_owned_descriptor_is_refused() {
        let owner = uid(1);
        let id = uid(100);
        let mut d = user_desc(owner, id);
        d.secret = SvcSecret::External {
            r#ref: "k8s:shared-thing#token".to_string(),
        };
        assert_eq!(
            check_descriptor(&d, &owner.to_string(), Some(&policy())).unwrap_err(),
            DescriptorRefusal::ExternalOnUserOwned
        );
    }

    #[test]
    fn p4_user_owned_key_must_equal_the_service_id() {
        let owner = uid(1);
        let id = uid(100);
        let mut d = user_desc(owner, id);
        d.secret = SvcSecret::Managed {
            key: uid(101).to_string(), // another service's key
        };
        assert_eq!(
            check_descriptor(&d, &owner.to_string(), Some(&policy())).unwrap_err(),
            DescriptorRefusal::KeyNotServiceId
        );
    }

    #[test]
    fn p10_user_owned_descriptor_is_refused_when_the_policy_is_absent() {
        let owner = uid(1);
        let id = uid(100);
        assert_eq!(
            check_descriptor(&user_desc(owner, id), &owner.to_string(), None).unwrap_err(),
            DescriptorRefusal::UserServicesDisabled
        );
    }

    #[test]
    fn template_descriptor_skips_the_boundary_but_not_owner_key_or_host_checks() {
        let owner = uid(1);
        let id = uid(100);
        let mut t = user_desc(owner, id);
        t.template = true;
        t.host = "api.other.org".to_string(); // outside host_patterns
        t.port = 9999; // outside ports
                       // R-C: no policy at all, host and port outside any pattern: still admitted for a template...
        let got =
            check_descriptor(&t, &owner.to_string(), None).expect("template skips the boundary");
        assert_eq!(
            got.required_binding,
            Some(HostBinding {
                host: "api.other.org".to_string(),
                port: 9999
            })
        );
        // ...but owner == pri, key == id, https/dns host and the deny-list inputs still apply.
        assert_eq!(
            check_descriptor(&t, &uid(2).to_string(), None).unwrap_err(),
            DescriptorRefusal::OwnerMismatch
        );
        assert_eq!(
            check_descriptor(&t, "", None).unwrap_err(),
            DescriptorRefusal::PrincipalMissing
        );
        let mut bad_key = t.clone();
        bad_key.secret = SvcSecret::Managed {
            key: uid(101).to_string(),
        };
        assert_eq!(
            check_descriptor(&bad_key, &owner.to_string(), None).unwrap_err(),
            DescriptorRefusal::KeyNotServiceId
        );
        let mut ext = t.clone();
        ext.secret = SvcSecret::External {
            r#ref: "k8s:x#y".to_string(),
        };
        assert_eq!(
            check_descriptor(&ext, &owner.to_string(), None).unwrap_err(),
            DescriptorRefusal::ExternalOnUserOwned
        );
        let mut lit = t.clone();
        lit.host = "10.96.5.5".to_string();
        assert_eq!(
            check_descriptor(&lit, &owner.to_string(), None).unwrap_err(),
            DescriptorRefusal::IpLiteralHost
        );
    }

    #[test]
    fn p4_principal_is_compared_as_a_parsed_uuid_not_as_a_string() {
        let owner = uid(0xABCDEF);
        let id = uid(100);
        // Same uuid, different textual form: accepted (parsed comparison).
        let upper = owner.to_string().to_uppercase();
        assert!(check_descriptor(&user_desc(owner, id), &upper, Some(&policy())).is_ok());
        let simple = owner.simple().to_string();
        assert!(check_descriptor(&user_desc(owner, id), &simple, Some(&policy())).is_ok());
    }

    #[test]
    fn p10_host_and_port_outside_the_policy_are_refused() {
        let owner = uid(1);
        let id = uid(100);
        let mut d = user_desc(owner, id);
        d.host = "api.other.org".to_string();
        assert_eq!(
            check_descriptor(&d, &owner.to_string(), Some(&policy())).unwrap_err(),
            DescriptorRefusal::HostNotAdmitted
        );
        let mut d = user_desc(owner, id);
        d.port = 9999;
        assert_eq!(
            check_descriptor(&d, &owner.to_string(), Some(&policy())).unwrap_err(),
            DescriptorRefusal::PortNotAdmitted
        );
    }

    #[test]
    fn operator_owned_descriptors_skip_the_user_boundary_but_not_structural_checks() {
        let id = uid(200);
        // Shared managed, no policy at all, host outside any pattern: allowed.
        let shared = SvcDescriptor {
            id,
            owner: None,
            host: "api.vendor.io".to_string(),
            port: 8443,
            path_prefix: "/v2/".to_string(),
            position: ServicePosition::Header {
                name: "x-api-key".to_string(),
            },
            secret: SvcSecret::Managed {
                key: "vendor-key".to_string(),
            },
            template: false,
        };
        let got = check_descriptor(&shared, "", None).unwrap();
        assert_eq!(
            got.locator,
            SecretLocator::Managed {
                owner: SecretOwner::Shared,
                key: "vendor-key".to_string()
            }
        );
        assert_eq!(got.required_binding, None);
        // External shared: the ref is parsed by the shared parser.
        let mut ext = shared.clone();
        ext.secret = SvcSecret::External {
            r#ref: "k8s:vendor#token".to_string(),
        };
        assert_eq!(
            check_descriptor(&ext, "", None).unwrap().locator,
            SecretLocator::External(parse_external_ref("k8s:vendor#token").unwrap())
        );
        // An unparseable external ref is refused.
        ext.secret = SvcSecret::External {
            r#ref: "nonsense".to_string(),
        };
        assert_eq!(
            check_descriptor(&ext, "", None).unwrap_err(),
            DescriptorRefusal::UnparseableExternalRef
        );
        // Empty / control-character shared key is refused.
        let mut bad_key = shared.clone();
        bad_key.secret = SvcSecret::Managed { key: String::new() };
        assert_eq!(
            check_descriptor(&bad_key, "", None).unwrap_err(),
            DescriptorRefusal::InvalidSecretKey
        );
        // Structural checks still apply to operator descriptors.
        let mut lit = shared.clone();
        lit.host = "10.96.5.5".to_string();
        assert_eq!(
            check_descriptor(&lit, "", None).unwrap_err(),
            DescriptorRefusal::IpLiteralHost
        );
        let mut zero = shared.clone();
        zero.port = 0;
        assert_eq!(
            check_descriptor(&zero, "", None).unwrap_err(),
            DescriptorRefusal::BadPort
        );
    }

    #[test]
    fn host_syntax_table() {
        for ok in [
            "api.acme.test",
            "a-b.example.co.uk",
            "xn--bcher-kva.example",
            "x1.io",
        ] {
            assert_eq!(validate_host(ok), Ok(()), "{ok}");
        }
        for bad in [
            "",
            "localhost",      // single label
            "API.acme.test",  // upper case
            "api.acme.test.", // trailing dot
            "a..b.test",      // empty label
            "-a.test",
            "a-.test",
            "a_b.test",
            "2130706433", // decimal IPv4
            "0x7f.1",     // hex / short IPv4 forms
            "127.1",
            "1.2.3.4.5", // numeric TLD
            "[::1]",
            "a.b.1",
        ] {
            assert!(validate_host(bad).is_err(), "{bad:?} must be refused");
        }
        assert_eq!(
            validate_host("10.0.0.1"),
            Err(DescriptorRefusal::IpLiteralHost)
        );
        assert_eq!(validate_host("::1"), Err(DescriptorRefusal::IpLiteralHost));
        let long_label = format!("{}.test", "a".repeat(64));
        assert!(validate_host(&long_label).is_err());
        let ok63 = format!("{}.test", "a".repeat(63));
        assert_eq!(validate_host(&ok63), Ok(()));
        let too_long = format!("{}.test", vec!["a".repeat(60); 5].join("."));
        assert!(validate_host(&too_long).is_err());
    }

    #[test]
    fn path_prefix_table() {
        for ok in ["", "/", "/v1", "/v1/", "/a/b-c_d.e~f"] {
            assert_eq!(validate_path_prefix(ok), Ok(()), "{ok:?}");
        }
        for bad in [
            "v1", // no leading slash
            "/v1?x=1",
            "/v1#frag",
            "/v1\\x",
            "/a/../b",
            "/a/%2e%2e/b",
            "/a b",
            "/a\nb",
            "/é",
        ] {
            assert!(validate_path_prefix(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn position_validation_and_forbidden_auth_header_names() {
        for ok in ["x-api-key", "X-Api-Key", "api-key", "private-token"] {
            assert!(header_name_allowed_for_auth(ok), "{ok}");
        }
        for bad in [
            "",
            "host",
            "Host",
            "content-length",
            "Transfer-Encoding",
            "connection",
            "upgrade",
            "te",
            "trailer",
            "keep-alive",
            "cookie",
            "proxy-authorization",
            "Proxy-Connection",
            "x-kubeclaw-token",
            "X-KubeClaw-Anything",
            "bad name",
        ] {
            assert!(!header_name_allowed_for_auth(bad), "{bad:?}");
        }
        assert_eq!(validate_position(&ServicePosition::Bearer), Ok(()));
        assert_eq!(
            validate_position(&ServicePosition::Header {
                name: "host".into()
            }),
            Err(DescriptorRefusal::BadPosition)
        );
        assert_eq!(
            validate_position(&ServicePosition::Basic {
                username: "al:ice".into()
            }),
            Err(DescriptorRefusal::BadPosition)
        );
        assert_eq!(
            validate_position(&ServicePosition::Basic {
                username: String::new()
            }),
            Err(DescriptorRefusal::BadPosition)
        );
        assert_eq!(
            validate_position(&ServicePosition::Body {
                field: String::new()
            }),
            Err(DescriptorRefusal::BadPosition)
        );
        assert_eq!(
            validate_position(&ServicePosition::Basic {
                username: "alice".into()
            }),
            Ok(())
        );
    }

    // ---- P3: binding --------------------------------------------------------

    #[test]
    fn p3_binding_ok_requires_an_exact_match_when_one_is_required() {
        let want = HostBinding {
            host: "api.acme.test".to_string(),
            port: 443,
        };
        let other_host = HostBinding {
            host: "evil.acme.test".to_string(),
            port: 443,
        };
        let other_port = HostBinding {
            host: "api.acme.test".to_string(),
            port: 8443,
        };
        assert!(binding_ok(Some(&want), Some(&want)));
        assert!(!binding_ok(Some(&want), Some(&other_host)));
        assert!(!binding_ok(Some(&want), Some(&other_port)));
        assert!(
            !binding_ok(Some(&want), None),
            "no stored binding is a mismatch"
        );
        assert!(binding_ok(None, None), "shared secrets carry no binding");
        assert!(binding_ok(None, Some(&want)));
    }

    // ---- stamping -----------------------------------------------------------

    fn hdrs(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn stamp_bearer_replaces_client_authorization_and_marks_it_sensitive() {
        let mut headers = hdrs(&[("authorization", "Bearer attacker")]);
        let mut body = Bytes::new();
        stamp_dynamic(&ServicePosition::Bearer, "sk-1", &mut body, &mut headers).unwrap();
        let v = headers.get("authorization").unwrap();
        assert_eq!(v, "Bearer sk-1");
        assert!(v.is_sensitive());
        assert_eq!(headers.get_all("authorization").iter().count(), 1);
    }

    #[test]
    fn stamp_header_replaces_every_client_value_of_that_header() {
        let mut headers = HeaderMap::new();
        headers.append("x-api-key", HeaderValue::from_static("attacker-1"));
        headers.append("x-api-key", HeaderValue::from_static("attacker-2"));
        let mut body = Bytes::new();
        stamp_dynamic(
            &ServicePosition::Header {
                name: "X-Api-Key".to_string(),
            },
            "sk-2",
            &mut body,
            &mut headers,
        )
        .unwrap();
        let all: Vec<_> = headers.get_all("x-api-key").iter().collect();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0], "sk-2");
        assert!(all[0].is_sensitive());
    }

    #[test]
    fn stamp_basic_uses_the_descriptor_username_not_the_request() {
        let mut headers = hdrs(&[("authorization", "Basic YXR0YWNrZXI6eA==")]);
        let mut body = Bytes::from_static(b"client_id=attacker");
        stamp_dynamic(
            &ServicePosition::Basic {
                username: "alice".to_string(),
            },
            "sk-3",
            &mut body,
            &mut headers,
        )
        .unwrap();
        let want = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("alice:sk-3")
        );
        assert_eq!(headers.get("authorization").unwrap(), want.as_str());
        assert_eq!(
            body,
            Bytes::from_static(b"client_id=attacker"),
            "body untouched"
        );
    }

    #[test]
    fn stamp_body_discards_the_client_value_and_drops_content_length() {
        let mut headers = hdrs(&[("content-length", "30")]);
        let mut body = Bytes::from_static(b"api_key=attacker&q=hello+world");
        stamp_dynamic(
            &ServicePosition::Body {
                field: "api_key".to_string(),
            },
            "sk 4&",
            &mut body,
            &mut headers,
        )
        .unwrap();
        let pairs: Vec<(String, String)> = form_urlencoded::parse(&body).into_owned().collect();
        assert!(pairs.contains(&("api_key".to_string(), "sk 4&".to_string())));
        assert!(pairs.contains(&("q".to_string(), "hello world".to_string())));
        assert_eq!(pairs.iter().filter(|(k, _)| k == "api_key").count(), 1);
        assert!(headers.get("content-length").is_none());
    }

    #[test]
    fn stamp_refuses_a_secret_that_is_not_a_valid_header_value() {
        let mut headers = HeaderMap::new();
        let mut body = Bytes::new();
        assert!(stamp_dynamic(
            &ServicePosition::Bearer,
            "line1\nline2",
            &mut body,
            &mut headers
        )
        .is_err());
        assert!(headers.is_empty());
    }

    // ---- paths ---------------------------------------------------------------

    #[test]
    fn split_dynamic_path_table() {
        let id = uid(7);
        let p = format!("/s/{id}");
        assert_eq!(split_dynamic_path(&p), Some((id, "")));
        let p = format!("/s/{id}/");
        assert_eq!(split_dynamic_path(&p), Some((id, "/")));
        let p = format!("/s/{id}/v1/models");
        assert_eq!(split_dynamic_path(&p), Some((id, "/v1/models")));
        let p = format!("/s/{id}/a%2fb/c");
        assert_eq!(
            split_dynamic_path(&p),
            Some((id, "/a%2fb/c")),
            "no decoding"
        );
        for bad in ["/s/", "/s/not-a-uuid/x", "/other/x", "/", "/s"] {
            assert_eq!(split_dynamic_path(bad), None, "{bad}");
        }
        assert!(is_dynamic_path("/s/anything"));
        assert!(!is_dynamic_path("/s"));
        assert!(!is_dynamic_path("/sx/abc"));
        assert!(!is_dynamic_path("/anthropic/v1/messages"));
    }

    #[test]
    fn join_upstream_path_table() {
        assert_eq!(join_upstream_path("", ""), "/");
        assert_eq!(join_upstream_path("", "/v1/x"), "/v1/x");
        assert_eq!(join_upstream_path("/api", ""), "/api/");
        assert_eq!(join_upstream_path("/api", "/v1/x"), "/api/v1/x");
        assert_eq!(join_upstream_path("/api/", "/v1/x"), "/api/v1/x");
        assert_eq!(join_upstream_path("/", "/v1/x"), "/v1/x");
    }

    // ---- startup helpers -------------------------------------------------------

    #[test]
    fn internal_ranges_are_required_for_non_file_backends_or_a_present_policy() {
        // required: non-file backend
        assert!(require_internal_ranges("kubernetes", false, true).is_err());
        assert!(require_internal_ranges("vault", false, true).is_err());
        // required: policy present
        assert!(require_internal_ranges("file", true, true).is_err());
        // unknown backend names fail closed (treated as "not file")
        assert!(require_internal_ranges("s3", false, true).is_err());
        // not required: file backend, no policy
        require_internal_ranges("file", false, true).unwrap();
        // satisfied
        require_internal_ranges("vault", true, false).unwrap();
        require_internal_ranges("kubernetes", false, false).unwrap();
    }

    #[test]
    fn load_policy_absent_is_none_malformed_is_an_error_valid_is_some() {
        assert!(load_policy_if_present(None).unwrap().is_none());
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("policy.json");
        assert!(
            load_policy_if_present(Some(&missing)).unwrap().is_none(),
            "an optional ConfigMap that is not mounted means user services are disabled"
        );
        std::fs::write(&missing, "{ not json").unwrap();
        assert!(
            load_policy_if_present(Some(&missing)).is_err(),
            "a present but malformed policy must stop the broker, not disable the boundary"
        );
        std::fs::write(
            &missing,
            r#"{"host_patterns":["*.acme.test"],"ports":[443],"max_services_per_user":20,"allow_private_cidrs":[]}"#,
        )
        .unwrap();
        let p = load_policy_if_present(Some(&missing)).unwrap().unwrap();
        assert_eq!(p.host_patterns, vec!["*.acme.test".to_string()]);
    }

    #[test]
    fn the_catalog_id_s_is_reserved_for_the_dynamic_route() {
        use crate::catalog::{Catalog, CatalogEntry, CredentialPosition, Destination};
        let entry = |id: &str| CatalogEntry {
            websocket: false,
            id: id.to_string(),
            destination: Destination::Host {
                host: "example.com".to_string(),
                port: 443,
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        };
        reject_reserved_catalog_ids(&Catalog {
            entries: vec![entry("anthropic"), entry("ss")],
        })
        .unwrap();
        let err = reject_reserved_catalog_ids(&Catalog {
            entries: vec![entry("anthropic"), entry("s")],
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("reserved for dynamic services"),
            "{err}"
        );
    }

    #[test]
    fn describe_policy_names_the_effective_state() {
        assert!(describe_policy(None).contains("DISABLED"));
        let text = describe_policy(Some(&policy()));
        assert!(text.contains("ENABLED"), "{text}");
        assert!(text.contains("*.acme.test"), "{text}");
    }

    // ---- audit + coded body ------------------------------------------------------

    #[test]
    fn audit_text_escapes_injection_and_has_no_value_parameter() {
        let id = uid(9);
        let owner = uid(1);
        let line = dynamic_audit_text(
            "user:al ice\nentry=fake",
            &owner.to_string(),
            id,
            Some(owner),
            "api.acme.test:443",
            "allowed",
        );
        assert!(!line.contains('\n'));
        assert!(line.contains(&format!("entry=svc:{id}")), "{line}");
        assert!(line.contains(&format!("owner={owner}")), "{line}");
        assert!(line.contains("dest=api.acme.test:443"), "{line}");
        assert!(line.contains("decision=allowed"), "{line}");
        assert!(line.contains("user:al\\ ice\\nentry\\=fake"), "{line}");
        let none = dynamic_audit_text("sub", "", id, None, "-", "denied");
        assert!(none.contains("pri=-") && none.contains("owner=-"), "{none}");
    }

    #[test]
    fn coded_refusal_is_json_with_a_fixed_message_and_the_code() {
        use axum::body::to_bytes;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            for (code, status) in [
                (CODE_SECRET_MISSING, StatusCode::FAILED_DEPENDENCY),
                (CODE_BINDING_MISMATCH, StatusCode::FORBIDDEN),
                (
                    CODE_SECRET_STORE_UNAVAILABLE,
                    StatusCode::SERVICE_UNAVAILABLE,
                ),
                (CODE_DESTINATION_DENIED, StatusCode::FORBIDDEN),
            ] {
                let resp = coded(
                    status,
                    code,
                    "detail that must not reach the client: sk-leak",
                );
                assert_eq!(resp.status(), status);
                assert_eq!(
                    resp.headers().get("content-type").unwrap(),
                    "application/json"
                );
                let bytes = to_bytes(resp.into_body(), 4096).await.unwrap();
                let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(v["code"], code);
                assert!(v["error"].is_string());
                assert!(!String::from_utf8_lossy(&bytes).contains("sk-leak"));
            }
        });
    }
}
