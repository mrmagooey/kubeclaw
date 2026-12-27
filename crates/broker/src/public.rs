//! Public egress (docs/specs/2026-10-24-v2-public-egress.md): a catalog destination for https hosts the caller names in
//! the request path, bounded by the operator's `hosts` / `any_public` and `ports`.
//!
//! One reqwest client per `public` entry, built at startup, each with its OWN `PinnedResolver`: `decision::public` applies THAT
//! entry's `allow_private_cidrs` and pins the survivors on THAT entry's instance, so one entry's opened /32 can never admit
//! a request made through a sibling (F9). The static `AppState.http` client is never used for these requests. The client
//! dials only what was pinned, so there is no check-then-connect gap.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::body::Bytes;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::Response;
use base64::Engine;
use kubeclaw_proto::TOKEN_HEADER;

use crate::catalog::{Catalog, CatalogEntry, Destination, ServableCatalog};
use crate::connect::Resolver;
use crate::decision::address::AddressInputs;
use crate::decision::{Allow, PinnedResolver};
use crate::dynamic::{build_dynamic_client, validate_allow_private_cidrs};
use crate::egress_report::{send_error_reason, Actor, Reason};
use crate::proxy::{opaque_error, public_audit_line, relay_upstream_response, AppState, PublicDecision};

/// One public entry's client and the `PinnedResolver` installed in it. The decision pins the addresses it checked for
/// THIS entry on THIS instance, so two entries naming the same host never share a pin.
struct EntryClient {
    client: reqwest::Client,
    pins: Arc<PinnedResolver>,
}

pub struct PublicEgress {
    clients: HashMap<String, EntryClient>,
    /// The extra trust roots every public client was built with, kept to build the one-shot client of a scoped request.
    extra_roots_pem: Option<Vec<u8>>,
    lookup: Arc<dyn Resolver>,
    internal_ranges: Vec<ipnet::Ipv4Net>,
    api_server: Option<Ipv4Addr>,
}

impl PublicEgress {
    /// Builds one client per `Public` entry of `catalog`, each with its own `PinnedResolver` (the decision applies that
    /// entry's `allow_private_cidrs` before pinning). It never reads a `ServicePolicy`, so the dynamic boundary's allow
    /// list is not inherited. Re-validates each entry's allow list (the same `validate_allow_private_cidrs`
    /// `validate_ranges` runs), so it is safe on a catalog nobody validated. `extra_roots_pem` is
    /// `KUBECLAW_DYNAMIC_CA_BUNDLE` (F11): extra trust roots on top of webpki for every public client. `lookup`,
    /// `internal_ranges` and `api_server` are kept for the decision (`address_inputs`).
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
            let pins = PinnedResolver::new();
            let client = build_dynamic_client(pins.clone(), extra_roots_pem)?;
            clients.insert(entry.id.clone(), EntryClient { client, pins });
        }
        Ok(PublicEgress {
            clients,
            extra_roots_pem: extra_roots_pem.map(<[u8]>::to_vec),
            lookup,
            internal_ranges: internal_ranges.to_vec(),
            api_server,
        })
    }

    /// The client for `entry_id`, or `None` (a Host entry, an unknown id). The caller answers `None` with a 500 opaque
    /// error -- never with a fallback to `AppState.http`.
    pub(crate) fn client(&self, entry_id: &str) -> Option<&reqwest::Client> {
        self.clients.get(entry_id).map(|c| &c.client)
    }

    /// The `PinnedResolver` installed in `entry_id`'s client.
    pub(crate) fn pins(&self, entry_id: &str) -> Option<&Arc<PinnedResolver>> {
        self.clients.get(entry_id).map(|c| &c.pins)
    }

    /// A client for ONE scoped request to `entry_id`: the same settings and roots as the entry's client, its own pin board
    /// and no connection pool. A scoped request's dial list was filtered by its task scope, so it must neither read a
    /// list pinned by another request for the same host nor reuse a connection another request opened.
    pub(crate) fn one_shot(&self, entry_id: &str) -> Option<(reqwest::Client, Arc<PinnedResolver>)> {
        self.clients.get(entry_id)?;
        let pins = PinnedResolver::new();
        let client = crate::dynamic::build_dynamic_client_with(pins.clone(), self.extra_roots_pem.as_deref(), false).ok()?;
        Some((client, pins))
    }

    /// What the public address policy reads: the lookup, internal ranges and API server this egress was built with.
    pub(crate) fn address_inputs(&self) -> AddressInputs<'_> {
        AddressInputs {
            lookup: &self.lookup,
            internal_ranges: &self.internal_ranges,
            api_server: self.api_server,
        }
    }

    /// The entry ids that have a client, sorted.
    pub fn entry_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.clients.keys().cloned().collect();
        ids.sort();
        ids
    }
}

/// The data plane of one public request, after `decide` allowed it: pin the checked addresses on this entry's client,
/// send, relay. Exactly one audit line on every outcome, never carrying the path or query; `opaque_error` details carry
/// the entry id and host only, and reqwest errors go through `without_url()` (they embed the full URL, query included,
/// otherwise).
pub(crate) async fn handle(
    state: &AppState,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
    reservation: Option<crate::body_budget::BodyReservation>,
    allow: Allow,
) -> Response {
    let who = Actor::who(&allow.actor);
    let id = allow.entry_id.as_str();
    let host = allow.dial_host();
    let port = allow.authority.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok());
    let public = state.public.as_ref();
    let one_shot = if allow.is_scoped() { public.and_then(|p| p.one_shot(id)) } else { None };
    let shared = (public.and_then(|p| p.client(id)), public.and_then(|p| p.pins(id)));
    let (client, pins) = match (&one_shot, shared, allow.is_scoped()) {
        (Some((c, p)), _, true) => (Some(c), Some(p)),
        // A scoped request with no one-shot client fails closed; it never falls back to the shared pool.
        (None, _, true) => (None, None),
        (_, (c, p), false) => (c, p),
    };
    let (Some(client), Some(pins)) = (client, pins) else {
        public_audit_line(who, id, host, port, PublicDecision::Error, None, Some(Reason::UpstreamError));
        return opaque_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("entry '{id}': no public egress client (never falling back to the static client)"),
            "upstream request failed",
        );
    };
    let out_headers = allow.apply_headers(&headers);
    let Ok(url) = reqwest::Url::parse(&format!("https://{}{}", allow.authority, allow.path_and_query)) else {
        public_audit_line(who, id, host, port, PublicDecision::Error, None, Some(Reason::UpstreamError));
        return opaque_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("entry '{id}': decided URL does not parse"),
            "upstream request failed",
        );
    };
    // The client resolves nothing itself: it dials exactly the list the decision checked, for the whole request.
    let _pin = pins.pin(host, &allow.dial);
    let sent = client.request(method, url).headers(out_headers).body(body).send().await;
    // The upload has gone out: its budget returns before the response is relayed, however long that takes.
    drop(reservation);
    match sent {
        Ok(resp) => {
            let status = resp.status();
            if status == StatusCode::SWITCHING_PROTOCOLS {
                // The Upgrade header was stripped, so a 101 is a hostile upstream; an upgrade is never relayed.
                public_audit_line(
                    who,
                    id,
                    host,
                    port,
                    PublicDecision::Denied,
                    Some(status.as_u16()),
                    Some(Reason::UpstreamError),
                );
                return opaque_error(
                    StatusCode::BAD_GATEWAY,
                    format!("entry '{id}': upstream replied 101 on the non-upgrade path"),
                    "upstream request failed",
                );
            }
            public_audit_line(who, id, host, port, PublicDecision::Allowed, Some(status.as_u16()), None);
            // A 3xx and its Location pass through unfollowed.
            relay_upstream_response(resp)
        }
        Err(e) => {
            public_audit_line(who, id, host, port, PublicDecision::Error, None, Some(send_error_reason(&e)));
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

/// T3: a strict dotted quad. `Ipv4Addr::from_str` accepts exactly four decimal octets with no leading zeros, so `127.1`,
/// `0x7f.0.0.1`, `010.0.0.1`, `2130706433` and `1.2.3.4.5` are not literals (and fail `validate_host`, so they are refused).
pub(crate) fn parse_ipv4_literal(host: &str) -> Option<Ipv4Addr> {
    host.parse::<Ipv4Addr>().ok()
}

/// H3: the CONNECT credential. `x-kubeclaw-token` if the header exists (its value alone; an empty or non-UTF-8 value is
/// "no credential", plan ruling 3), else `Proxy-Authorization: Basic base64(<user>:<token>)` with the username ignored.
/// A non-Basic scheme, invalid base64, invalid UTF-8, no `:` or an empty token is `None`. Read ONLY on CONNECT.
/// Only the first of repeated `x-kubeclaw-token` / `Proxy-Authorization` headers is read.
pub(crate) fn connect_credential(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get(TOKEN_HEADER) {
        return v.to_str().ok().filter(|s| !s.is_empty()).map(str::to_string);
    }
    let raw = headers.get(header::PROXY_AUTHORIZATION)?.to_str().ok()?;
    let (scheme, b64) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (_user, token) = text.split_once(':')?;
    (!token.is_empty()).then(|| token.to_string())
}

/// T8: the catalog's `Public` and `Tcp` entries, in catalog order, whose id is in `creds` and which admit `host:port`
/// by their OWN rule (`public_admits` / `tcp_admits`, the one definition each). A host that is neither a strict IPv4
/// literal nor a DNS name (single label, trailing dot, `127.1`, `0x7f.1`, upper case) admits nothing. A literal is
/// only ever admitted by a Tcp entry (a Public entry refuses it, even under `any_public`). A Public entry that carries
/// `requests` is never a candidate (path-mode only). `host` must be the
/// `normalize_authority` output.
pub(crate) fn connect_candidates<'a>(
    catalog: &'a ServableCatalog,
    creds: &[String],
    host: &str,
    port: u16,
) -> Vec<&'a CatalogEntry> {
    let literal = parse_ipv4_literal(host).is_some();
    if !literal && crate::dynamic::validate_host(host).is_err() {
        return Vec::new();
    }
    catalog
        .entries()
        .iter()
        .filter(|e| creds.iter().any(|c| c == &e.id))
        .filter(|e| match &e.destination {
            // A Public entry with `requests` is path-mode only: a CONNECT has no path for a rule to read.
            Destination::Public { .. } => {
                !literal && !e.has_rules() && e.public_admits(host, port).is_ok()
            }
            Destination::Tcp { .. } => e.tcp_admits(host, port).is_ok(),
            _ => false,
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PickError {
    /// Every address was denied for every candidate.
    Denied,
    /// The whole answer was IPv6.
    NotIpv4,
}

impl PickError {
    /// The audit `reason=` value.
    #[cfg(test)]
    pub(crate) fn reason(&self) -> Reason {
        match self {
            PickError::Denied => Reason::DenyList,
            PickError::NotIpv4 => Reason::NotIpv4,
        }
    }
}

/// T4: the allow list a connect candidate's dial filter uses: a Public entry's `allow_private_cidrs`, a Tcp entry's
/// `cidrs`. `None` for any other kind (skipped).
fn connect_allow(entry: &CatalogEntry) -> Option<&[ipnet::Ipv4Net]> {
    match &entry.destination {
        Destination::Public { public } => Some(&public.allow_private_cidrs),
        Destination::Tcp { tcp } => Some(&tcp.cidrs),
        _ => None,
    }
}

/// H4 + H8 + T4: one answer set (the lookup, or a literal as a one-element list), filtered per candidate with THAT
/// candidate's allow list; the first candidate with a surviving address wins and its first survivor is the pinned
/// dial address.
pub(crate) fn pick_connect_dial<'a>(
    addrs: &[SocketAddr],
    candidates: &[&'a CatalogEntry],
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<Ipv4Addr>,
) -> Result<(&'a CatalogEntry, SocketAddr), PickError> {
    for entry in candidates {
        let Some(allow) = connect_allow(entry) else {
            continue;
        };
        let (survivors, _) = crate::dynamic::filter_dynamic_addrs(addrs.to_vec(), internal_ranges, api_server, allow);
        if let Some(first) = survivors.first() {
            return Ok((entry, *first));
        }
    }
    if !addrs.is_empty() && addrs.iter().all(|a| a.is_ipv6()) {
        Err(PickError::NotIpv4)
    } else {
        Err(PickError::Denied)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::IpAddr;

    use super::*;
    use crate::catalog::{CatalogEntry, CredentialPosition, PublicPolicy};
    use crate::dynamic::HostMapResolver;

    fn public_entry(id: &str, allow: &[&str]) -> CatalogEntry {
        CatalogEntry {
            requests: None,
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
            requests: None,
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

    #[test]
    fn each_entry_owns_its_own_pin_board() {
        // The allow_private_cidrs of an entry are applied by the decision before it pins on THAT entry's instance (F9):
        // two entries never share a board, so one entry's pinned private address is invisible to the other's client.
        let catalog = Catalog {
            entries: vec![public_entry("open", &["192.168.9.9/32"]), public_entry("closed", &[])],
        };
        let egress = PublicEgress::new(&catalog, &internal(), None, None, lookup(&[])).unwrap();
        let open = egress.pins("open").unwrap();
        let closed = egress.pins("closed").unwrap();
        assert!(!Arc::ptr_eq(open, closed));
        assert!(egress.pins("missing").is_none());
    }

    #[tokio::test]
    async fn a_public_client_resolves_nothing_by_itself() {
        // Nothing pinned: the name fails closed (a connect error), whatever the lookup could have answered.
        let catalog = Catalog {
            entries: vec![public_entry("open", &["192.168.9.9/32"])],
        };
        let egress = PublicEgress::new(
            &catalog,
            &internal(),
            None,
            None,
            lookup(&[("x.acme.test", "192.168.9.9")]),
        )
        .unwrap();
        let err = egress
            .client("open")
            .unwrap()
            .get("https://x.acme.test:1/")
            .send()
            .await
            .expect_err("nothing is pinned");
        assert!(err.is_connect(), "{err}");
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

#[cfg(test)]
mod connect_tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use axum::http::{header, HeaderMap, HeaderValue};
    use base64::Engine;

    use super::*;
    use crate::catalog::{Catalog, CatalogEntry, CredentialPosition, Destination, PublicPolicy};

    fn pe(id: &str, hosts: &[&str], any_public: bool, ports: &[u16], allow: &[&str]) -> CatalogEntry {
        CatalogEntry {
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination: Destination::Public {
                public: PublicPolicy {
                    hosts: hosts.iter().map(|h| h.to_string()).collect(),
                    any_public,
                    ports: ports.to_vec(),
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
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination: Destination::Host {
                host: "h.example".into(),
                port: 8080,
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        }
    }

    fn tunnel_entry(id: &str) -> CatalogEntry {
        CatalogEntry {
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination: Destination::Tunnel {
                tunnel_host: "api.acme.test".into(),
                tunnel_port: 8443,
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        }
    }

    fn servable(entries: Vec<CatalogEntry>) -> crate::catalog::ServableCatalog {
        // A catalog with Public entries needs non-empty internal ranges (`validate_ranges`), or `into_servable` panics.
        Catalog { entries }
            .into_servable(&["10.96.0.0/12".parse().unwrap()], None)
            .unwrap()
    }

    fn basic(user_and_token: &str) -> HeaderValue {
        let b64 = base64::engine::general_purpose::STANDARD.encode(user_and_token);
        HeaderValue::from_str(&format!("Basic {b64}")).unwrap()
    }

    #[test]
    fn connect_credential_table() {
        let mut h = HeaderMap::new();
        assert_eq!(connect_credential(&h), None, "nothing presented");
        // Basic, any username (including empty); the token is everything after the FIRST colon.
        for (user_token, want) in [("kubeclaw:tok.en", "tok.en"), (":tok", "tok"), ("any:a:b", "a:b")] {
            h.insert(header::PROXY_AUTHORIZATION, basic(user_token));
            assert_eq!(connect_credential(&h).as_deref(), Some(want), "{user_token}");
        }
        // The scheme is case-insensitive.
        let b64 = base64::engine::general_purpose::STANDARD.encode("u:tok");
        h.insert(
            header::PROXY_AUTHORIZATION,
            HeaderValue::from_str(&format!("bAsIc {b64}")).unwrap(),
        );
        assert_eq!(connect_credential(&h).as_deref(), Some("tok"));
        // Everything else is "no credential".
        let std_b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        for bad in [
            "Bearer abc".to_string(),
            "Basic !!!not-base64!!!".to_string(),
            format!("Basic {}", std_b64(&[0xff, 0xfe, b':', b'x'])), // not UTF-8
            format!("Basic {}", std_b64(b"no-colon-here")),
            format!("Basic {}", std_b64(b"user:")), // empty token
            "Basic".to_string(),
            String::new(),
        ] {
            h.insert(header::PROXY_AUTHORIZATION, HeaderValue::from_str(&bad).unwrap());
            assert_eq!(connect_credential(&h), None, "{bad:?}");
        }
    }

    #[test]
    fn x_kubeclaw_token_wins_and_does_not_fall_through_when_unusable() {
        let mut h = HeaderMap::new();
        h.insert(header::PROXY_AUTHORIZATION, basic("u:from-basic"));
        h.insert("x-kubeclaw-token", HeaderValue::from_static("from-header"));
        assert_eq!(connect_credential(&h).as_deref(), Some("from-header"));
        // Plan ruling 3: present-but-empty is "no credential", not a fall-through to Proxy-Authorization.
        h.insert("x-kubeclaw-token", HeaderValue::from_static(""));
        assert_eq!(connect_credential(&h), None);
        h.insert("x-kubeclaw-token", HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap());
        assert_eq!(connect_credential(&h), None);
    }

    #[test]
    fn connect_candidates_table() {
        let cat = servable(vec![
            pe("p-globs", &["api.acme.test", "*.pub.acme.test"], false, &[8443], &[]),
            pe("p-any", &[], true, &[443, 8443], &[]),
            pe("p-other", &["other.test"], false, &[443], &[]),
            host_entry("h-entry"),
            tunnel_entry("t-entry"),
        ]);
        let ids = |creds: &[&str], host: &str, port: u16| -> Vec<String> {
            let creds: Vec<String> = creds.iter().map(|c| c.to_string()).collect();
            connect_candidates(&cat, &creds, host, port)
                .iter()
                .map(|e| e.id.clone())
                .collect()
        };
        // Catalog order, not creds order; only ids in creds.
        assert_eq!(ids(&["p-any", "p-globs"], "api.acme.test", 8443), ["p-globs", "p-any"]);
        assert_eq!(ids(&["p-globs"], "api.acme.test", 8443), ["p-globs"]);
        assert_eq!(ids(&["p-any"], "x.pub.acme.test", 8443), ["p-any"]);
        // Port not listed, host not admitted, id not in creds.
        assert!(ids(&["p-globs"], "api.acme.test", 443).is_empty());
        assert!(ids(&["p-other"], "api.acme.test", 443).is_empty());
        assert!(ids(&[], "api.acme.test", 8443).is_empty());
        // Host / Tunnel entries named in creds are ignored.
        assert!(ids(&["h-entry", "t-entry"], "api.acme.test", 8443).is_empty());
        // Spellings the public rule refuses even under any_public: IP literal, single label, empty label, trailing dot.
        for bad in [
            "127.0.0.1",
            "10.0.0.5",
            "localhost",
            "a..b.test",
            "api.acme.test.",
            ".acme.test",
            "[::1]",
        ] {
            assert!(ids(&["p-any"], bad, 443).is_empty(), "{bad}");
        }
    }

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn pick_connect_dial_applies_each_candidates_own_allow_list() {
        let internal: Vec<ipnet::Ipv4Net> = vec!["10.96.0.0/12".parse().unwrap()];
        let none = pe("no-allow", &[], true, &[443], &[]);
        let open = pe("open-32", &["a.test"], false, &[443], &["192.168.58.13/32"]);
        let private = [sa("192.168.58.13:443")];
        // Only the entry that opens the /32 may dial it.
        assert_eq!(
            pick_connect_dial(&private, &[&none], &internal, None),
            Err(PickError::Denied)
        );
        let (e, a) = pick_connect_dial(&private, &[&open], &internal, None).unwrap();
        assert_eq!((e.id.as_str(), a), ("open-32", sa("192.168.58.13:443")));
        // A mixed answer: the denied half is dropped and the first survivor is dialled (public 8.8.4.4).
        let mixed = [sa("10.96.5.5:443"), sa("8.8.4.4:443")];
        assert_eq!(
            pick_connect_dial(&mixed, &[&none], &internal, None).unwrap().1,
            sa("8.8.4.4:443")
        );
        // An allow list never re-opens the cluster ranges, loopback, link-local or "this network".
        for denied in ["10.96.5.5:443", "127.0.0.1:443", "169.254.169.254:443", "0.1.2.3:443"] {
            assert_eq!(
                pick_connect_dial(&[sa(denied)], &[&open], &internal, None),
                Err(PickError::Denied),
                "{denied}"
            );
        }
        assert_eq!(
            pick_connect_dial(
                &[sa("8.8.4.4:443")],
                &[&none],
                &internal,
                Some(Ipv4Addr::new(8, 8, 4, 4))
            ),
            Err(PickError::Denied),
            "the API server address"
        );
    }

    /// Review Focus 2 (H4): an `any_public` entry without an allow list, listed first, must not shadow the entry that
    /// opens the private /32.
    #[test]
    fn an_earlier_any_public_entry_does_not_shadow_a_later_entry_that_opens_a_private_32() {
        let internal: Vec<ipnet::Ipv4Net> = vec!["10.96.0.0/12".parse().unwrap()];
        let any = pe("a-any", &[], true, &[8443], &[]);
        let narrow = pe("b-narrow", &["api.acme.test"], false, &[8443], &["192.168.58.13/32"]);
        let answer = [sa("192.168.58.13:8443")];
        let (e, a) = pick_connect_dial(&answer, &[&any, &narrow], &internal, None).unwrap();
        assert_eq!((e.id.as_str(), a), ("b-narrow", sa("192.168.58.13:8443")));
        // Control: with only the shadowing entry the same answer is refused.
        assert_eq!(
            pick_connect_dial(&answer, &[&any], &internal, None),
            Err(PickError::Denied)
        );
        // Control: a public answer is taken by the FIRST candidate.
        let (e, _) = pick_connect_dial(&[sa("8.8.4.4:8443")], &[&any, &narrow], &internal, None).unwrap();
        assert_eq!(e.id, "a-any");
    }

    #[test]
    fn an_all_ipv6_answer_is_not_ipv4_and_a_mixed_one_uses_its_ipv4_half() {
        let any = pe("a-any", &[], true, &[443], &[]);
        let v6 = [sa("[2001:db8::1]:443"), sa("[::ffff:8.8.4.4]:443")];
        assert_eq!(pick_connect_dial(&v6, &[&any], &[], None), Err(PickError::NotIpv4));
        assert_eq!(PickError::NotIpv4.reason(), Reason::NotIpv4);
        assert_eq!(PickError::Denied.reason(), Reason::DenyList);
        let mixed = [sa("[2001:db8::1]:443"), sa("8.8.4.4:443")];
        assert_eq!(
            pick_connect_dial(&mixed, &[&any], &[], None).unwrap().1,
            sa("8.8.4.4:443")
        );
    }

    #[test]
    fn connect_credential_edge_cases() {
        let std_b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
        let mut h = HeaderMap::new();
        // Unpadded base64 is rejected by the STANDARD engine: no credential.
        let unpadded = std_b64("u:tok").trim_end_matches('=').to_string();
        assert_ne!(unpadded, std_b64("u:tok"), "fixture must actually be unpadded");
        h.insert(
            header::PROXY_AUTHORIZATION,
            HeaderValue::from_str(&format!("Basic {unpadded}")).unwrap(),
        );
        assert_eq!(connect_credential(&h), None);
        // A double space after the scheme is tolerated (the payload is trimmed); it must not panic.
        h.insert(
            header::PROXY_AUTHORIZATION,
            HeaderValue::from_str(&format!("Basic  {}", std_b64("u:tok"))).unwrap(),
        );
        assert_eq!(connect_credential(&h).as_deref(), Some("tok"));
        // Repeated headers: only the first is read.
        let mut h = HeaderMap::new();
        h.append(header::PROXY_AUTHORIZATION, basic("u:first"));
        h.append(header::PROXY_AUTHORIZATION, basic("u:second"));
        assert_eq!(connect_credential(&h).as_deref(), Some("first"));
    }

    /// T3: a strict dotted quad only. Everything `Ipv4Addr::from_str` refuses is not a literal (and fails `validate_host`).
    #[test]
    fn parse_ipv4_literal_table() {
        for (s, want) in [
            ("10.0.0.1", Some(Ipv4Addr::new(10, 0, 0, 1))),
            ("198.51.100.9", Some(Ipv4Addr::new(198, 51, 100, 9))),
            ("0.0.0.0", Some(Ipv4Addr::new(0, 0, 0, 0))),
            ("255.255.255.255", Some(Ipv4Addr::new(255, 255, 255, 255))),
            ("127.1", None),
            ("0x7f.0.0.1", None),
            ("010.0.0.1", None),
            ("1.2.3.4.5", None),
            ("1.2.3", None),
            ("2130706433", None),
            ("256.1.1.1", None),
            ("1.2.3.4:80", None),
            ("1.2.3.4.", None),
            (" 1.2.3.4", None),
            ("+1.2.3.4", None),
            ("::1", None),
            ("[::1]", None),
            ("api.acme.test", None),
            ("", None),
        ] {
            assert_eq!(parse_ipv4_literal(s), want, "{s:?}");
            if want.is_none() && !s.is_empty() {
                // A non-literal is refused by the name rule too: the two checks together leave no bypass.
                assert!(
                    s == "api.acme.test" || crate::dynamic::validate_host(s).is_err(),
                    "{s:?} must not be a valid DNS name"
                );
            }
        }
    }

    #[test]
    fn an_unnormalised_uppercase_host_yields_no_candidates() {
        let cat = servable(vec![pe("p-any", &[], true, &[443], &[])]);
        let creds = vec!["p-any".to_string()];
        assert!(connect_candidates(&cat, &creds, "API.Example.com", 443).is_empty());
        assert_eq!(connect_candidates(&cat, &creds, "api.example.com", 443).len(), 1);
    }

    #[test]
    fn a_mixed_ipv6_and_denied_ipv4_answer_is_denied_not_not_ipv4() {
        let internal: Vec<ipnet::Ipv4Net> = vec!["10.96.0.0/12".parse().unwrap()];
        let any = pe("a-any", &[], true, &[443], &[]);
        let mixed = [sa("[2001:db8::1]:443"), sa("10.96.5.5:443")];
        assert_eq!(
            pick_connect_dial(&mixed, &[&any], &internal, None),
            Err(PickError::Denied)
        );
    }

    fn te(id: &str, hosts: &[&str], cidrs: &[&str], ports: &[u16]) -> CatalogEntry {
        CatalogEntry {
            requests: None,
            websocket: false,
            id: id.to_string(),
            destination: Destination::Tcp {
                tcp: crate::catalog::TcpPolicy {
                    hosts: hosts.iter().map(|h| h.to_string()).collect(),
                    cidrs: cidrs.iter().map(|c| c.parse().unwrap()).collect(),
                    ports: ports.to_vec(),
                },
            },
            scheme: Default::default(),
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        }
    }

    /// T8: Public and Tcp entries named in creds form ONE candidate list, in catalog order, each admitting by its own
    /// rule.
    #[test]
    fn connect_candidates_mixes_public_and_tcp_in_catalog_order() {
        let cat = servable(vec![
            pe("p-first", &["db.corp.test"], false, &[5432], &[]),
            te("t-second", &["db.corp.test"], &["198.51.100.0/24"], &[5432]),
            pe("p-any", &[], true, &[5432], &[]),
            te("t-cidr", &[], &["198.51.100.0/24"], &[22]),
        ]);
        let ids = |creds: &[&str], host: &str, port: u16| -> Vec<String> {
            let creds: Vec<String> = creds.iter().map(|c| c.to_string()).collect();
            connect_candidates(&cat, &creds, host, port)
                .iter()
                .map(|e| e.id.clone())
                .collect()
        };
        let all = ["t-cidr", "p-any", "t-second", "p-first"]; // creds order is irrelevant
        assert_eq!(ids(&all, "db.corp.test", 5432), ["p-first", "t-second", "p-any"]);
        assert_eq!(ids(&["t-second"], "db.corp.test", 5432), ["t-second"]);
        assert_eq!(ids(&["p-first"], "db.corp.test", 5432), ["p-first"]);
        // Only entries named in creds; a port outside every entry admits nothing.
        assert!(ids(&[], "db.corp.test", 5432).is_empty());
        assert!(ids(&all, "db.corp.test", 5433).is_empty());
        // A name is admitted by tcp hosts only when it matches.
        assert_eq!(ids(&all, "x.other.test", 5432), ["p-any"]);
    }

    /// T3/T8: a literal can only have tcp candidates (public refuses literals, even under any_public).
    #[test]
    fn a_literal_authority_has_only_tcp_candidates() {
        let cat = servable(vec![
            pe("p-any", &[], true, &[22], &[]),
            te("t-cidr", &[], &["198.51.100.0/24"], &[22]),
            te("t-name", &["db.corp.test"], &[], &[22]),
        ]);
        let creds: Vec<String> = ["p-any", "t-cidr", "t-name"].iter().map(|c| c.to_string()).collect();
        let ids = |host: &str, port: u16| -> Vec<String> {
            connect_candidates(&cat, &creds, host, port)
                .iter()
                .map(|e| e.id.clone())
                .collect()
        };
        assert_eq!(ids("198.51.100.9", 22), ["t-cidr"]);
        for none in ["198.51.101.9", "10.0.0.5", "127.0.0.1"] {
            assert!(ids(none, 22).is_empty(), "{none}: not inside any cidr");
        }
        assert!(ids("198.51.100.9", 80).is_empty(), "port");
        // Non-strict numeric spellings are neither literals nor names: no candidate at all, even under any_public.
        for bad in [
            "198.51.100",
            "0xc6.51.100.9",
            "0306.51.100.9",
            "3325256713",
            "198.51.100.09",
            "[::1]",
            "198.51.100.9.",
        ] {
            // (the dotted spelling is the raw, pre-normalisation form; `normalize_authority` makes it the bare
            // literal on the wire)
            assert!(ids(bad, 22).is_empty(), "{bad}");
        }
        // Control: the name still resolves through the name rules.
        assert_eq!(ids("db.corp.test", 22), ["p-any", "t-name"]);
    }

    /// T4: a private answer survives only inside `cidrs`; a PUBLIC answer survives even outside `cidrs` for a name
    /// (pinned, Review Focus 3); the non-overridable deny-list always applies; a candidate list falls through like
    /// item 2's H4.
    #[test]
    fn pick_connect_dial_uses_cidrs_for_tcp_candidates() {
        let internal: Vec<ipnet::Ipv4Net> = vec!["10.96.0.0/12".parse().unwrap()];
        let inside = te("t-in", &["db.corp.test"], &["192.168.58.13/32"], &[8443]);
        let elsewhere = te("t-out", &["db.corp.test"], &["198.51.100.0/24"], &[8443]);
        let private = [sa("192.168.58.13:8443")];
        // Private space: only the entry whose cidrs contain it may dial it.
        let (e, a) = pick_connect_dial(&private, &[&inside], &internal, None).unwrap();
        assert_eq!((e.id.as_str(), a), ("t-in", sa("192.168.58.13:8443")));
        assert_eq!(
            pick_connect_dial(&private, &[&elsewhere], &internal, None),
            Err(PickError::Denied)
        );
        // Fall-through: an earlier candidate that cannot dial it does not shadow a later one that can.
        let (e, _) = pick_connect_dial(&private, &[&elsewhere, &inside], &internal, None).unwrap();
        assert_eq!(e.id, "t-in");
        // T4 pin: a public answer outside cidrs is dialled (cidrs do not confine names).
        let public = [sa("8.8.4.4:8443")];
        assert_eq!(
            pick_connect_dial(&public, &[&inside], &internal, None).unwrap().1,
            sa("8.8.4.4:8443")
        );
        // The deny-list is never re-opened: loopback, link-local, "this network", the cluster range, the API server.
        let wide = te(
            "t-wide",
            &["db.corp.test"],
            &["127.0.0.1/32", "169.254.169.254/32", "10.96.5.5/32", "0.1.2.3/32"],
            &[8443],
        );
        for denied in [
            "127.0.0.1:8443",
            "169.254.169.254:8443",
            "10.96.5.5:8443",
            "0.1.2.3:8443",
        ] {
            assert_eq!(
                pick_connect_dial(&[sa(denied)], &[&wide], &internal, None),
                Err(PickError::Denied),
                "{denied}"
            );
        }
        assert_eq!(
            pick_connect_dial(
                &[sa("8.8.4.4:8443")],
                &[&inside],
                &internal,
                Some(Ipv4Addr::new(8, 8, 4, 4))
            ),
            Err(PickError::Denied),
            "the API server address"
        );
        // Mixed kinds keep their own allow lists: a public entry's allow_private_cidrs is not a tcp entry's cidrs.
        let open_pub = pe("p-open", &["db.corp.test"], false, &[8443], &["192.168.58.13/32"]);
        let (e, _) = pick_connect_dial(&private, &[&elsewhere, &open_pub], &internal, None).unwrap();
        assert_eq!(e.id, "p-open");
        // A non-connect entry in the list is skipped, not an error.
        assert_eq!(
            pick_connect_dial(&private, &[&host_entry("h")], &internal, None),
            Err(PickError::Denied)
        );
    }

    /// Review Focus 2/3: a literal is filtered exactly like a resolved answer (the handler passes it as a one-element
    /// list).
    #[test]
    fn a_literal_candidate_is_filtered_like_a_resolved_answer() {
        let internal: Vec<ipnet::Ipv4Net> = vec!["10.96.0.0/12".parse().unwrap()];
        let t = te("t-lit", &[], &["192.168.58.10/32", "8.8.8.0/24"], &[18080]);
        for (literal, ok) in [
            ("192.168.58.10:18080", true),
            ("8.8.8.8:18080", true),
            ("192.168.58.11:18080", false),
        ] {
            let got = pick_connect_dial(&[sa(literal)], &[&t], &internal, None);
            assert_eq!(got.is_ok(), ok, "{literal}");
            if ok {
                let (entry, addr) = got.unwrap();
                assert_eq!((entry.id.as_str(), addr), ("t-lit", sa(literal)), "{literal}");
            }
        }
        // A hand-built entry (bypassing validation) that lists a deny-listed address still cannot dial it.
        let evil = te(
            "t-evil",
            &[],
            &["127.0.0.1/32", "169.254.169.254/32", "0.0.0.0/32"],
            &[18080],
        );
        for denied in ["127.0.0.1:18080", "169.254.169.254:18080", "0.0.0.0:18080"] {
            assert_eq!(
                pick_connect_dial(&[sa(denied)], &[&evil], &internal, None),
                Err(PickError::Denied),
                "{denied}"
            );
        }
    }
}
