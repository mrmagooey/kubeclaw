//! I10: a `reqwest::dns::Resolve` hook installed as the broker's single
//! outbound `reqwest::Client`'s DNS resolver (`proxy::hardened_client_builder`).
//! It resolves a Host entry's hostname, discards every address
//! `ipv4_is_denied` would reject and every non-IPv4 address (fail closed --
//! mirrors `connect.rs::resolve_and_check`'s `CheckError::NotIpv4` rule),
//! and returns only the survivors. Because reqwest's
//! `HttpConnector<DynResolver>` connects only to the addresses this hook
//! returns, there is no separate resolve-then-check step for a rebinding
//! attacker to race between -- the TOCTOU `connect.rs`'s tunnel path
//! already closed is closed here the same way, by construction, not by
//! convention.
//!
//! The one exemption: a hostname ending in `.svc.cluster.local` is never
//! filtered against the deny-list (though it is still held to the
//! IPv4-only rule). Those names are answered authoritatively by CoreDNS's
//! `kubernetes` plugin -- never forwarded upstream, so they cannot be
//! rebound from outside the cluster -- and are the only supported way to
//! name an in-cluster upstream from a catalog Host entry (every existing
//! Host entry in `e2e/manifests/broker.yaml` already uses this form).
//!
//! [`literal_host_denied`] is the second half of I10, not exercised through
//! this module's `Resolve` impl at all: hyper-util's `HttpConnector` skips
//! the DNS resolver hook entirely whenever a request's host is already an
//! IP literal (confirmed against the compiled `hyper-util` 0.1.20 source,
//! `connect::http::HttpConnector::call_async` -- "If the host is already an
//! IP addr ... skip resolving the dns"), so a catalog `Host` entry
//! configured with a literal address would otherwise never reach
//! [`FilteringResolver`] at all. `proxy.rs`'s Host path calls
//! [`literal_host_denied`] itself, pre-dial, for exactly that shape of
//! entry -- a genuine hostname is untouched by it and still goes through
//! the DNS hook above as normal.
use std::net::SocketAddr;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

use crate::catalog::ipv4_is_denied;

/// True for a hostname the `.svc.cluster.local` exemption covers.
///
/// `pub(crate)`: D3 fix round 2 (Task 5's spec review, finding #1) --
/// `connect::resolve_and_check`'s `exempt` parameter, computed by its
/// `websocket::handle` caller, reuses this exact function rather than a
/// second `.ends_with(".svc.cluster.local")` copy -- a WS upgrade on a
/// `Host` entry must resolve under EXACTLY the same address policy as
/// that entry's ordinary HTTP requests (spec W1), and having one single
/// definition of the exemption is what makes that guaranteed rather than
/// merely intended. `connect::handle`'s own (Tunnel) call site never
/// passes `true` here -- Tunnel's stricter, unexempted policy is
/// unchanged.
pub(crate) fn is_cluster_local_exempt(host: &str) -> bool {
    host.ends_with(".svc.cluster.local")
}

/// Label-wise parse of an in-cluster Service name: `Some((service, namespace))` ONLY for exactly
/// `<service>.<namespace>.svc.cluster.local` (5 labels, `service` and `namespace` DNS-1123 labels: lowercase
/// `[a-z0-9-]`, 1..=63, not starting or ending with `-`). Uppercase, a trailing dot, extra or missing labels and
/// empty labels are all `None`. Unlike [`is_cluster_local_exempt`] (a suffix test, unchanged) this cannot be spoofed
/// by `x.ns.svc.cluster.local.attacker.example` or satisfied by a deeper name; G6a's endpoint validation uses it.
pub fn cluster_local_service_parts(host: &str) -> Option<(&str, &str)> {
    fn label(s: &str) -> bool {
        let b = s.as_bytes();
        !b.is_empty()
            && b.len() <= 63
            && b.iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
            && b[0] != b'-'
            && b[b.len() - 1] != b'-'
    }
    let labels: Vec<&str> = host.split('.').collect();
    let [service, namespace, "svc", "cluster", "local"] = labels.as_slice() else {
        return None;
    };
    (label(service) && label(namespace)).then_some((*service, *namespace))
}

/// I10: whether a catalog `Host` entry's configured `host`, if it is
/// already an IP literal, must be denied under the same rule
/// [`FilteringResolver`] applies to a resolved address -- `Some(true)` to
/// deny, `Some(false)` to allow. Returns `None` when `host` isn't an IP
/// literal at all (a genuine hostname): that shape is left entirely to
/// `FilteringResolver`, which this function does not duplicate.
///
/// No `.svc.cluster.local` exemption applies here -- that exemption is for
/// a *hostname* CoreDNS answers authoritatively; a literal IP has no name
/// for the exemption to match in the first place.
pub fn literal_host_denied(
    host: &str,
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<std::net::Ipv4Addr>,
) -> Option<bool> {
    if let Ok(v4) = host.parse::<std::net::Ipv4Addr>() {
        return Some(ipv4_is_denied(v4, internal_ranges, api_server));
    }
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        // Fail closed on an IPv6 literal, unconditionally -- the same rule
        // `filter_addrs` applies to an IPv6 answer (coherence review N1):
        // `ipv4_is_denied` cannot even be evaluated against it, so "not
        // matched by the deny-list" must never be read as "passed".
        return Some(true);
    }
    None
}

#[cfg(test)]
mod literal_host_denied_tests {
    use super::*;

    fn ranges() -> Vec<ipnet::Ipv4Net> {
        vec![
            "10.244.0.0/16".parse().unwrap(),
            "10.96.0.0/12".parse().unwrap(),
        ]
    }

    #[test]
    fn an_internal_v4_literal_is_denied() {
        assert_eq!(
            literal_host_denied("10.96.5.5", &ranges(), None),
            Some(true)
        );
    }

    #[test]
    fn a_public_v4_literal_is_allowed() {
        assert_eq!(
            literal_host_denied("93.184.216.34", &ranges(), None),
            Some(false)
        );
    }

    #[test]
    fn a_v6_literal_is_denied_regardless_of_range() {
        assert_eq!(
            literal_host_denied("2001:db8::1", &ranges(), None),
            Some(true)
        );
    }

    #[test]
    fn a_genuine_hostname_is_not_a_literal_at_all() {
        assert_eq!(
            literal_host_denied("api.anthropic.com", &ranges(), None),
            None
        );
        assert_eq!(literal_host_denied("localhost", &ranges(), None), None);
    }
}

/// The pure decision `resolve` delegates to, split out so it is testable
/// with no real DNS lookup involved.
pub(crate) fn filter_addrs(
    addrs: Vec<SocketAddr>,
    exempt: bool,
    internal_ranges: &[ipnet::Ipv4Net],
    api_server: Option<std::net::Ipv4Addr>,
) -> Vec<SocketAddr> {
    addrs
        .into_iter()
        .filter(|addr| match addr {
            SocketAddr::V4(v4) => exempt || !ipv4_is_denied(*v4.ip(), internal_ranges, api_server),
            // Fail closed on IPv6 unconditionally, exempt or not:
            // `ipv4_is_denied` cannot even be evaluated against an IPv6
            // address, so "not matched by the deny-list" must never be
            // read as "passed" (coherence review N1). This cluster and
            // KUBECLAW_INTERNAL_RANGES are IPv4-only by convention, so a
            // real in-cluster name is never expected to answer AAAA.
            SocketAddr::V6(_) => false,
        })
        .collect()
}

#[cfg(test)]
mod filter_tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn v4(s: &str) -> SocketAddr {
        SocketAddr::new(std::net::IpAddr::V4(s.parse().unwrap()), 0)
    }
    fn v6(s: &str) -> SocketAddr {
        SocketAddr::new(std::net::IpAddr::V6(s.parse().unwrap()), 0)
    }
    fn ranges() -> Vec<ipnet::Ipv4Net> {
        vec![
            "10.244.0.0/16".parse().unwrap(),
            "10.96.0.0/12".parse().unwrap(),
        ]
    }

    #[test]
    fn an_internal_only_answer_is_denied() {
        let survivors = filter_addrs(vec![v4("10.96.5.5")], false, &ranges(), None);
        assert!(survivors.is_empty());
    }

    #[test]
    fn a_mixed_answer_keeps_only_the_public_addresses() {
        let survivors = filter_addrs(
            vec![v4("10.96.5.5"), v4("93.184.216.34")],
            false,
            &ranges(),
            None,
        );
        assert_eq!(survivors, vec![v4("93.184.216.34")]);
    }

    #[test]
    fn an_ipv6_only_answer_is_denied() {
        let survivors = filter_addrs(vec![v6("2001:db8::1")], false, &ranges(), None);
        assert!(survivors.is_empty());
    }

    #[test]
    fn n1_a_mixed_a_and_aaaa_answer_denies_the_aaaa_half_and_keeps_the_public_a() {
        // Coherence review N1: a mixed answer must not let the AAAA half
        // slip through unfiltered -- only the surviving IPv4 address
        // comes back.
        let survivors = filter_addrs(
            vec![v6("2001:db8::1"), v4("93.184.216.34")],
            false,
            &ranges(),
            None,
        );
        assert_eq!(survivors, vec![v4("93.184.216.34")]);
    }

    #[test]
    fn a_svc_cluster_local_name_is_exempt_from_the_deny_list() {
        // Positive control: the SAME internal address is denied when not
        // exempt (test above), kept when exempt.
        let survivors = filter_addrs(vec![v4("10.96.5.5")], true, &ranges(), None);
        assert_eq!(survivors, vec![v4("10.96.5.5")]);
    }

    #[test]
    fn a_svc_cluster_local_exempt_answer_still_denies_ipv6() {
        // The exemption is scoped to the deny-list check, not to the
        // IPv4-only rule (spec delta #3).
        let survivors = filter_addrs(vec![v6("2001:db8::1")], true, &ranges(), None);
        assert!(survivors.is_empty());
    }

    #[test]
    fn the_api_server_address_is_denied_even_outside_internal_ranges() {
        let api: Ipv4Addr = "203.0.113.9".parse().unwrap();
        let survivors = filter_addrs(vec![v4("203.0.113.9")], false, &ranges(), Some(api));
        assert!(survivors.is_empty());
    }

    #[test]
    fn is_cluster_local_exempt_matches_only_the_suffix() {
        assert!(is_cluster_local_exempt("broker.kubeclaw.svc.cluster.local"));
        assert!(!is_cluster_local_exempt(
            "evil.svc.cluster.local.attacker.example"
        ));
        assert!(!is_cluster_local_exempt("api.anthropic.com"));
    }
}

/// Returned (boxed) from [`FilteringResolver::resolve`] when every
/// resolved address was filtered out. `proxy.rs`'s dial `Err(e)` branch
/// downcasts for this via [`is_resolver_denied`] to turn the resulting
/// `reqwest::Error` into a 403 with an audit line, instead of the
/// generic 502 an ordinary connection failure gets.
#[derive(Debug)]
pub struct ResolverDenied {
    pub host: String,
    /// True when the answer was non-empty and every address in it was IPv6 (the broker dials IPv4 only): reported as
    /// `not_ipv4` rather than `deny_list`.
    pub not_ipv4: bool,
}

impl std::fmt::Display for ResolverDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "every address '{}' resolved to was rejected by the internal-range deny-list",
            self.host
        )
    }
}

impl std::error::Error for ResolverDenied {}

/// True if `err`'s source chain contains a [`ResolverDenied`] -- reqwest
/// wraps whatever a `Resolve` hook returns several layers deep (through
/// hyper_util's connector, then hyper, then reqwest's own `Error`), so a
/// plain `downcast_ref` on `err` itself never matches; this walks
/// `source()` until it finds the marker or runs out of chain.
pub fn is_resolver_denied(err: &reqwest::Error) -> bool {
    resolver_denied(err).is_some()
}

/// The [`ResolverDenied`] in `err`'s source chain, if any.
pub fn resolver_denied(err: &reqwest::Error) -> Option<&ResolverDenied> {
    use std::error::Error as _;
    let mut source: Option<&(dyn std::error::Error + 'static)> = err.source();
    while let Some(e) = source {
        if let Some(d) = e.downcast_ref::<ResolverDenied>() {
            return Some(d);
        }
        source = e.source();
    }
    None
}

/// True for a non-empty answer made only of IPv6 addresses.
pub(crate) fn all_ipv6(addrs: &[SocketAddr]) -> bool {
    !addrs.is_empty() && addrs.iter().all(SocketAddr::is_ipv6)
}

/// Installed as the broker's single outbound `reqwest::Client`'s DNS
/// resolver. There is no other resolution path a Host (or Range) entry's
/// hostname/address goes through -- this is the ONLY place to forget the
/// check, and it can't be forgotten because it's load-bearing for every
/// request the client makes.
pub struct FilteringResolver {
    internal_ranges: Vec<ipnet::Ipv4Net>,
    api_server: Option<std::net::Ipv4Addr>,
}

impl FilteringResolver {
    pub fn new(
        internal_ranges: Vec<ipnet::Ipv4Net>,
        api_server: Option<std::net::Ipv4Addr>,
    ) -> Self {
        Self {
            internal_ranges,
            api_server,
        }
    }
}

impl Resolve for FilteringResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let internal_ranges = self.internal_ranges.clone();
        let api_server = self.api_server;
        Box::pin(async move {
            let exempt = is_cluster_local_exempt(&host);
            // Port 0: reqwest fills in the request's real port itself once
            // this returns (`Resolve::resolve`'s own doc comment) -- this
            // hook only ever decides which ADDRESSES are acceptable.
            // `tokio::net::lookup_host` also accepts a literal IP string
            // directly (no real DNS query), which is exactly how a Range
            // entry's already-resolved dial address reaches this hook too.
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            let not_ipv4 = all_ipv6(&addrs);
            let survivors = filter_addrs(addrs, exempt, &internal_ranges, api_server);
            if survivors.is_empty() {
                crate::metrics::dns_denied();
                return Err(Box::new(ResolverDenied {
                    host: host.clone(),
                    not_ipv4,
                })
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(survivors.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod denied_marker_tests {
    use super::*;

    #[tokio::test]
    async fn a_real_connect_failure_to_an_unbound_port_is_not_a_resolver_denial() {
        // Positive control for is_resolver_denied's negative case: a
        // request that fails for an ordinary reason (nothing listening)
        // must not be classified as a resolver denial.
        let client = reqwest::Client::new();
        let err = client
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .expect_err("port 1 has nothing listening");
        assert!(!is_resolver_denied(&err));
    }
}

#[cfg(test)]
mod cluster_local_service_parts_tests {
    use super::*;

    #[test]
    fn cluster_local_service_parts_table() {
        for (host, want) in [
            ("docs.acme.svc.cluster.local", Some(("docs", "acme"))),
            ("a-b.c-d.svc.cluster.local", Some(("a-b", "c-d"))),
            ("0.9.svc.cluster.local", Some(("0", "9"))),
            // A punycode (`xn--`) label is plain `[a-z0-9-]`: the caller's parser already ASCII-folds IDNA.
            (
                "xn--bcher-kva.acme.svc.cluster.local",
                Some(("xn--bcher-kva", "acme")),
            ),
        ] {
            assert_eq!(cluster_local_service_parts(host), want, "{host}");
        }
        let long = format!("{}.acme.svc.cluster.local", "a".repeat(64));
        let ok63 = format!("{}.acme.svc.cluster.local", "a".repeat(63));
        assert!(
            cluster_local_service_parts(&ok63).is_some(),
            "63 is the label limit"
        );
        let ns63 = format!("docs.{}.svc.cluster.local", "n".repeat(63));
        assert_eq!(
            cluster_local_service_parts(&ns63).map(|(s, n)| (s, n.len())),
            Some(("docs", 63)),
            "a 63-char namespace is the limit"
        );
        let ns64 = format!("docs.{}.svc.cluster.local", "n".repeat(64));
        for bad in [
            "",
            "localhost",
            ns64.as_str(),
            "Docs.acme.svc.cluster.local", // uppercase: the caller's parser lower-cases first
            "docs.acme.SVC.cluster.local",
            "docs.acme.svc.cluster.local.",  // trailing dot
            "acme.svc.cluster.local",        // 4 labels: no service label
            "x.docs.acme.svc.cluster.local", // 6 labels
            ".acme.svc.cluster.local",       // empty service
            "docs..svc.cluster.local",       // empty namespace
            "do_cs.acme.svc.cluster.local",  // not a DNS character
            "-docs.acme.svc.cluster.local",
            "docs-.acme.svc.cluster.local",
            "docs.acme.svc.cluster.example",
            "docs.acme.svc.cluster.local.attacker.example",
            long.as_str(),
        ] {
            assert_eq!(cluster_local_service_parts(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_suffix_exemption_is_unchanged_by_the_label_wise_helper() {
        // Task 3 adds a helper next to the suffix test and does not touch it (the broker's behaviour does not move).
        assert!(is_cluster_local_exempt("a.b.svc.cluster.local"));
        assert!(
            is_cluster_local_exempt("x.y.z.svc.cluster.local"),
            "the suffix test still accepts what the helper refuses"
        );
        assert!(!is_cluster_local_exempt(
            "a.svc.cluster.local.attacker.example"
        ));
        assert!(!is_cluster_local_exempt("example.com"));
    }
}
