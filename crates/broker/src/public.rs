//! Public egress (docs/specs/2026-10-24-v2-public-egress.md): a catalog destination for https hosts the caller names in
//! the request path, bounded by the operator's `hosts` / `any_public` and `ports`.
//!
//! One reqwest client per `public` entry, built at startup: the client's DNS resolver ([`DynamicResolver`]) closes over THAT
//! entry's `allow_private_cidrs`, so one entry's opened /32 can never admit a request made through a sibling (F9). The
//! static `AppState.http` client is never used for these requests (it lacks the private-space deny-list). The resolver
//! filters the one lookup reqwest performs and reqwest dials only what it returns, so there is no check-then-connect gap.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Arc;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;

use crate::catalog::{parse_public_target, Catalog, CatalogEntry, Destination, PublicError};
use crate::connect::Resolver;
use crate::dns_filter::is_resolver_denied;
use crate::dynamic::{build_dynamic_client, validate_allow_private_cidrs, DynamicResolver};
use crate::proxy::{
    drop_proxy_authorization, opaque_error, public_audit_line, relay_upstream_response, AppState, PublicDecision,
};

pub struct PublicEgress {
    clients: HashMap<String, reqwest::Client>,
}

impl PublicEgress {
    /// Builds one client per `Public` entry of `catalog` with that entry's own `allow_private_cidrs`. It never reads a
    /// `ServicePolicy`, so the dynamic boundary's allow list is not inherited. Re-validates each entry's allow list (the
    /// same `validate_allow_private_cidrs` `validate_ranges` runs), so it is safe on a catalog nobody validated.
    /// `extra_roots_pem` is `KUBECLAW_DYNAMIC_CA_BUNDLE` (F11): extra trust roots on top of webpki for every public client.
    pub fn new(
        catalog: &Catalog,
        internal_ranges: &[ipnet::Ipv4Net],
        api_server: Option<Ipv4Addr>,
        extra_roots_pem: Option<&[u8]>,
        lookup: Arc<dyn Resolver>,
    ) -> anyhow::Result<Self> {
        let mut clients = HashMap::new();
        for entry in &catalog.entries {
            let Destination::Public { public } = &entry.destination else {
                continue;
            };
            // The catalog does not enforce id uniqueness; a duplicate would pair one entry's policy with another's client.
            if clients.contains_key(&entry.id) {
                anyhow::bail!("duplicate public entry id '{}'", entry.id);
            }
            validate_allow_private_cidrs(&public.allow_private_cidrs, internal_ranges, api_server)
                .map_err(|e| anyhow::anyhow!("entry '{}': {e}", entry.id))?;
            let resolver =
                DynamicResolver::new(lookup.clone(), internal_ranges, api_server, &public.allow_private_cidrs);
            clients.insert(entry.id.clone(), build_dynamic_client(resolver, extra_roots_pem)?);
        }
        Ok(PublicEgress { clients })
    }

    /// The client for `entry_id`, or `None` (a Host entry, an unknown id). The caller answers `None` with a 500 opaque
    /// error -- never with a fallback to `AppState.http`.
    pub(crate) fn client(&self, entry_id: &str) -> Option<&reqwest::Client> {
        self.clients.get(entry_id)
    }

    /// The entry ids that have a client, sorted.
    pub fn entry_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.clients.keys().cloned().collect();
        ids.sort();
        ids
    }
}

/// Serves one request to a `Destination::Public` entry. Called from `proxy_handler` AFTER `verify_capability_token`, so the
/// destination in `upstream_path` is parsed only for an authenticated caller. Steps (4.4): resolve the destination, take the
/// entry's client, build the https URL (scheme hardcoded) and re-check it, send, relay. Exactly one audit line on every
/// path, never carrying the path or query; `opaque_error` details carry the entry id and host only, and reqwest errors go
/// through `without_url()` (they embed the full URL, query included, otherwise).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    state: &AppState,
    entry: &CatalogEntry,
    principal: Option<String>,
    method: Method,
    query: Option<&str>,
    upstream_path: &str,
    mut out_headers: HeaderMap,
    body: Bytes,
) -> Response {
    let who = principal.as_deref().unwrap_or("anonymous");
    let id = entry.id.as_str();

    let (host, port, path) = match entry.resolve_public_destination(upstream_path) {
        Ok(t) => t,
        Err(e) => {
            // Name the validated host and port only when the shape checks passed (the policy refused them).
            let (host, port) = match e {
                PublicError::Malformed => ("-".to_string(), None),
                PublicError::HostNotAllowed | PublicError::PortNotAllowed => parse_public_target(upstream_path)
                    .map(|(h, p, _)| (h, Some(p)))
                    .unwrap_or(("-".to_string(), None)),
            };
            public_audit_line(who, id, &host, port, PublicDecision::Denied, None);
            return opaque_error(
                StatusCode::FORBIDDEN,
                format!("entry '{id}': destination rejected: {e:?}"),
                "destination not allowed",
            );
        }
    };

    let Some(client) = state.public.as_ref().and_then(|p| p.client(id)) else {
        public_audit_line(who, id, &host, Some(port), PublicDecision::Error, None);
        return opaque_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("entry '{id}': no public egress client (never falling back to the static client)"),
            "upstream request failed",
        );
    };

    // The scheme is hardcoded: a public entry has no `scheme` field and is https only.
    let mut url = format!("https://{host}:{port}{path}");
    if let Some(query) = query {
        url.push('?');
        url.push_str(query);
    }
    let parsed = match reqwest::Url::parse(&url) {
        Ok(u) => u,
        Err(e) => {
            public_audit_line(who, id, &host, Some(port), PublicDecision::Denied, None);
            return opaque_error(
                StatusCode::BAD_REQUEST,
                format!("entry '{id}': upstream URL does not parse: {e}"),
                "request malformed",
            );
        }
    };
    // Belt and braces (as dynamic::handle): the parsed URL must still name exactly the validated scheme, host and port.
    if parsed.scheme() != "https"
        || parsed.host_str() != Some(host.as_str())
        || parsed.port_or_known_default() != Some(port)
    {
        public_audit_line(who, id, &host, Some(port), PublicDecision::Denied, None);
        return opaque_error(
            StatusCode::FORBIDDEN,
            format!("entry '{id}': parsed upstream URL does not match the validated destination"),
            "destination not allowed",
        );
    }

    drop_proxy_authorization(&mut out_headers);
    match client
        .request(method, parsed)
        .headers(out_headers)
        .body(body)
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status();
            if status == StatusCode::SWITCHING_PROTOCOLS {
                // The Upgrade header was stripped, so a 101 is a hostile upstream; an upgrade is never relayed.
                public_audit_line(
                    who,
                    id,
                    &host,
                    Some(port),
                    PublicDecision::Denied,
                    Some(status.as_u16()),
                );
                return opaque_error(
                    StatusCode::BAD_GATEWAY,
                    format!("entry '{id}': upstream replied 101 on the non-upgrade path"),
                    "upstream request failed",
                );
            }
            public_audit_line(
                who,
                id,
                &host,
                Some(port),
                PublicDecision::Allowed,
                Some(status.as_u16()),
            );
            // A 3xx and its Location pass through unfollowed.
            relay_upstream_response(resp)
        }
        Err(e) if is_resolver_denied(&e) => {
            public_audit_line(who, id, &host, Some(port), PublicDecision::Denied, None);
            opaque_error(
                StatusCode::FORBIDDEN,
                format!("entry '{id}': every address for {host} was denied"),
                "destination not allowed",
            )
        }
        Err(e) => {
            public_audit_line(who, id, &host, Some(port), PublicDecision::Error, None);
            opaque_error(
                StatusCode::BAD_GATEWAY,
                format!("entry '{id}': upstream request failed: {}", e.without_url()),
                "upstream request failed",
            )
        }
    }
}

/// The startup line naming one public entry (4.6): the one fact an operator compares with their NetworkPolicy (m2d E10).
/// `None` for any other entry kind.
pub fn accepted_line(entry: &CatalogEntry) -> Option<String> {
    let Destination::Public { public } = &entry.destination else {
        return None;
    };
    let cidrs: Vec<String> = public.allow_private_cidrs.iter().map(|n| n.to_string()).collect();
    Some(format!(
        "kubeclaw-broker: accepted public entry '{}' hosts={:?} any_public={} ports={:?} allow_private_cidrs={:?}",
        entry.id, public.hosts, public.any_public, public.ports, cidrs
    ))
}

/// The startup WARN for `any_public: true` (4.6): the bound is removed, so every principal holding the grant can reach any
/// public DNS name. `None` for a `hosts` entry and for any other entry kind.
pub fn any_public_warning(entry: &CatalogEntry) -> Option<String> {
    let Destination::Public { public } = &entry.destination else {
        return None;
    };
    public.any_public.then(|| {
        format!(
            "kubeclaw-broker: WARN public entry '{0}' has any_public=true: every principal granted credential:{0} can reach any public DNS name on ports {1:?}; prefer hosts",
            entry.id, public.ports
        )
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::IpAddr;
    use std::time::Duration;

    use super::*;
    use crate::catalog::{CatalogEntry, CredentialPosition, PublicPolicy};
    use crate::dns_filter::is_resolver_denied;
    use crate::dynamic::HostMapResolver;

    fn public_entry(id: &str, allow: &[&str]) -> CatalogEntry {
        CatalogEntry {
            websocket: false,
            id: id.to_string(),
            destination: Destination::Public {
                public: PublicPolicy {
                    hosts: vec!["*.acme.test".to_string()],
                    any_public: false,
                    ports: vec![443],
                    allow_private_cidrs: allow.iter().map(|c| c.parse().unwrap()).collect(),
                },
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        }
    }

    fn host_entry(id: &str) -> CatalogEntry {
        CatalogEntry {
            destination: Destination::Host {
                host: "example.com".into(),
                port: 443,
            },
            ..public_entry(id, &[])
        }
    }

    fn internal() -> Vec<ipnet::Ipv4Net> {
        vec!["10.96.0.0/12".parse().unwrap()]
    }

    fn lookup(answers: &[(&str, &str)]) -> Arc<dyn Resolver> {
        let map: HashMap<String, Vec<IpAddr>> = answers
            .iter()
            .map(|(h, ip)| (h.to_string(), vec![ip.parse().unwrap()]))
            .collect();
        Arc::new(HostMapResolver(map))
    }

    #[test]
    fn builds_one_client_per_public_entry_and_none_for_other_entries() {
        let catalog = Catalog {
            entries: vec![
                public_entry("pub-b", &[]),
                host_entry("plain"),
                public_entry("pub-a", &[]),
            ],
        };
        let egress = PublicEgress::new(&catalog, &internal(), None, None, lookup(&[])).unwrap();
        assert_eq!(egress.entry_ids(), vec!["pub-a".to_string(), "pub-b".to_string()]);
        assert!(egress.client("pub-a").is_some() && egress.client("pub-b").is_some());
        assert!(
            egress.client("plain").is_none(),
            "a Host entry never gets a public client"
        );
        assert!(egress.client("missing").is_none());
    }

    #[test]
    fn a_catalog_without_public_entries_builds_an_empty_egress() {
        let catalog = Catalog {
            entries: vec![host_entry("plain")],
        };
        assert!(PublicEgress::new(&catalog, &[], None, None, lookup(&[]))
            .unwrap()
            .entry_ids()
            .is_empty());
    }

    #[test]
    fn refuses_an_allow_private_list_that_overlaps_internal_ranges_naming_the_entry() {
        let catalog = Catalog {
            entries: vec![public_entry("pub-a", &["10.96.0.0/16"])],
        };
        let err = PublicEgress::new(&catalog, &internal(), None, None, lookup(&[]))
            .err()
            .expect("must refuse")
            .to_string();
        assert!(err.starts_with("entry 'pub-a': "), "{err}");
        // Control: a disjoint private /32 is accepted.
        let ok = Catalog {
            entries: vec![public_entry("pub-a", &["192.168.58.13/32"])],
        };
        assert!(PublicEgress::new(&ok, &internal(), None, None, lookup(&[])).is_ok());
    }

    #[test]
    fn refuses_duplicate_public_entry_ids_naming_the_id() {
        let catalog = Catalog {
            entries: vec![public_entry("dup", &[]), public_entry("dup", &["192.168.58.13/32"])],
        };
        let err = PublicEgress::new(&catalog, &internal(), None, None, lookup(&[]))
            .err()
            .expect("must refuse")
            .to_string();
        assert!(err.contains("duplicate") && err.contains("'dup'"), "{err}");
        // Control: a Host entry sharing an id with a public entry is not a public duplicate.
        let ok = Catalog {
            entries: vec![public_entry("dup", &[]), host_entry("other")],
        };
        assert!(PublicEgress::new(&ok, &internal(), None, None, lookup(&[])).is_ok());
    }

    #[test]
    fn refuses_a_bad_ca_bundle() {
        let catalog = Catalog {
            entries: vec![public_entry("pub-a", &[])],
        };
        assert!(PublicEgress::new(&catalog, &internal(), None, Some(b"not a pem bundle"), lookup(&[])).is_err());
    }

    /// "dialled" = the resolver let the name through (the connect then fails or times out: nothing listens there).
    async fn outcome(c: &reqwest::Client, host: &str) -> &'static str {
        match tokio::time::timeout(Duration::from_millis(500), c.get(format!("https://{host}:1/")).send()).await {
            Err(_) | Ok(Ok(_)) => "dialled",
            Ok(Err(e)) if is_resolver_denied(&e) => "denied",
            Ok(Err(_)) => "dialled",
        }
    }

    #[tokio::test]
    async fn each_entrys_client_carries_its_own_allow_private_cidrs() {
        // One name, one private address, two entries: only the entry that lists the /32 may dial it (F9).
        let catalog = Catalog {
            entries: vec![public_entry("open", &["192.168.9.9/32"]), public_entry("closed", &[])],
        };
        let egress = PublicEgress::new(
            &catalog,
            &internal(),
            None,
            None,
            lookup(&[("x.acme.test", "192.168.9.9")]),
        )
        .unwrap();
        assert_eq!(outcome(egress.client("closed").unwrap(), "x.acme.test").await, "denied");
        assert_eq!(outcome(egress.client("open").unwrap(), "x.acme.test").await, "dialled");
    }

    #[test]
    fn accepted_line_names_everything_an_operator_compares_with_their_networkpolicy() {
        let mut e = public_entry("web-public", &["192.168.58.13/32"]);
        assert_eq!(
            accepted_line(&e).unwrap(),
            "kubeclaw-broker: accepted public entry 'web-public' hosts=[\"*.acme.test\"] any_public=false ports=[443] allow_private_cidrs=[\"192.168.58.13/32\"]"
        );
        assert!(
            accepted_line(&host_entry("plain")).is_none(),
            "only public entries are announced"
        );
        let Destination::Public { public } = &mut e.destination else {
            unreachable!()
        };
        public.hosts.clear();
        public.any_public = true;
        public.ports = vec![443, 8443];
        assert!(accepted_line(&e)
            .unwrap()
            .contains("hosts=[] any_public=true ports=[443, 8443]"));
    }

    #[test]
    fn the_any_public_warning_text_is_exact_and_only_for_any_public() {
        let mut e = public_entry("web-public", &[]);
        assert!(any_public_warning(&e).is_none(), "a hosts entry does not warn");
        assert!(any_public_warning(&host_entry("plain")).is_none());
        let Destination::Public { public } = &mut e.destination else {
            unreachable!()
        };
        public.hosts.clear();
        public.any_public = true;
        public.ports = vec![443, 8443];
        assert_eq!(
            any_public_warning(&e).unwrap(),
            "kubeclaw-broker: WARN public entry 'web-public' has any_public=true: every principal granted credential:web-public can reach any public DNS name on ports [443, 8443]; prefer hosts"
        );
    }
}
