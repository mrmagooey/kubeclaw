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

use crate::catalog::{Catalog, Destination};
use crate::connect::Resolver;
use crate::dynamic::{build_dynamic_client, validate_allow_private_cidrs, DynamicResolver};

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
            let Destination::Public { public } = &entry.destination else { continue };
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::IpAddr;
    use std::time::Duration;

    use super::*;
    use crate::catalog::{CatalogEntry, CredentialPosition, PublicPolicy};
    use crate::dynamic::HostMapResolver;
    use crate::dns_filter::is_resolver_denied;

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
            destination: Destination::Host { host: "example.com".into(), port: 443 },
            ..public_entry(id, &[])
        }
    }

    fn internal() -> Vec<ipnet::Ipv4Net> {
        vec!["10.96.0.0/12".parse().unwrap()]
    }

    fn lookup(answers: &[(&str, &str)]) -> Arc<dyn Resolver> {
        let map: HashMap<String, Vec<IpAddr>> =
            answers.iter().map(|(h, ip)| (h.to_string(), vec![ip.parse().unwrap()])).collect();
        Arc::new(HostMapResolver(map))
    }

    #[test]
    fn builds_one_client_per_public_entry_and_none_for_other_entries() {
        let catalog = Catalog { entries: vec![public_entry("pub-b", &[]), host_entry("plain"), public_entry("pub-a", &[])] };
        let egress = PublicEgress::new(&catalog, &internal(), None, None, lookup(&[])).unwrap();
        assert_eq!(egress.entry_ids(), vec!["pub-a".to_string(), "pub-b".to_string()]);
        assert!(egress.client("pub-a").is_some() && egress.client("pub-b").is_some());
        assert!(egress.client("plain").is_none(), "a Host entry never gets a public client");
        assert!(egress.client("missing").is_none());
    }

    #[test]
    fn a_catalog_without_public_entries_builds_an_empty_egress() {
        let catalog = Catalog { entries: vec![host_entry("plain")] };
        assert!(PublicEgress::new(&catalog, &[], None, None, lookup(&[])).unwrap().entry_ids().is_empty());
    }

    #[test]
    fn refuses_an_allow_private_list_that_overlaps_internal_ranges_naming_the_entry() {
        let catalog = Catalog { entries: vec![public_entry("pub-a", &["10.96.0.0/16"])] };
        let err = PublicEgress::new(&catalog, &internal(), None, None, lookup(&[])).err().expect("must refuse").to_string();
        assert!(err.starts_with("entry 'pub-a': "), "{err}");
        // Control: a disjoint private /32 is accepted.
        let ok = Catalog { entries: vec![public_entry("pub-a", &["192.168.58.13/32"])] };
        assert!(PublicEgress::new(&ok, &internal(), None, None, lookup(&[])).is_ok());
    }

    #[test]
    fn refuses_a_bad_ca_bundle() {
        let catalog = Catalog { entries: vec![public_entry("pub-a", &[])] };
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
        let catalog = Catalog { entries: vec![public_entry("open", &["192.168.9.9/32"]), public_entry("closed", &[])] };
        let egress = PublicEgress::new(&catalog, &internal(), None, None, lookup(&[("x.acme.test", "192.168.9.9")])).unwrap();
        assert_eq!(outcome(egress.client("closed").unwrap(), "x.acme.test").await, "denied");
        assert_eq!(outcome(egress.client("open").unwrap(), "x.acme.test").await, "dialled");
    }
}
