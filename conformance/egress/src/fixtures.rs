//! Plain data a plane is started from: entries, secrets, DNS, CA, keyring; plus entry factories and a throwaway PKI.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use ipnet::Ipv4Net;
use kubeclaw_broker::connect::{Resolver, DEFAULT_IDLE_TIMEOUT};
use kubeclaw_broker::{
    CatalogEntry, CredentialId, CredentialPosition, Destination, HostBinding, KeyRing,
    PublicPolicy, SecretError, SecretLocator, SecretOwner, SecretRef, SecretStore, ServicePolicy,
    ServicePosition, StoredSecret, SvcDescriptor, SvcSecret, TcpPolicy, UpstreamScheme,
};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::upstream::Upstream;

/// The one message `local_ip` panics with.
pub const NO_IFACE_MSG: &str = "conformance-egress needs one outbound-routable non-loopback IPv4 interface (UDP connect to 8.8.8.8:80 failed)";

/// This host's outbound-routable non-loopback IPv4 address (cached).
pub fn local_ip() -> Ipv4Addr {
    static ADDR: OnceLock<Ipv4Addr> = OnceLock::new();
    *ADDR.get_or_init(|| {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").expect(NO_IFACE_MSG);
        socket.connect("8.8.8.8:80").expect(NO_IFACE_MSG);
        match socket.local_addr().expect(NO_IFACE_MSG).ip() {
            IpAddr::V4(v4) => v4,
            IpAddr::V6(_) => panic!("{NO_IFACE_MSG}"),
        }
    })
}

/// A case name as an entry-id suffix.
pub fn slug(case: &str) -> String {
    case.replace('_', "-")
}

/// In-memory secret store: file locators and managed/external locators share one map.
#[derive(Default)]
pub struct FixtureSecrets {
    map: Mutex<HashMap<SecretLocator, (String, Option<HostBinding>)>>,
    unavailable: std::sync::atomic::AtomicBool,
    reads: AtomicUsize,
}

impl FixtureSecrets {
    pub fn put_file(&self, name: &str, key: &str, value: &str) {
        let loc = SecretLocator::File {
            name: name.to_string(),
            key: key.to_string(),
        };
        self.put_managed(loc, value, None);
    }

    pub fn put_managed(&self, loc: SecretLocator, value: &str, binding: Option<HostBinding>) {
        self.map
            .lock()
            .unwrap()
            .insert(loc, (value.to_string(), binding));
    }

    pub fn set_unavailable(&self, on: bool) {
        self.unavailable.store(on, Ordering::SeqCst);
    }

    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl SecretStore for FixtureSecrets {
    async fn get(&self, r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(SecretError::Unavailable(
                "fixture store switched off".to_string(),
            ));
        }
        match self.map.lock().unwrap().get(r) {
            Some((value, binding)) => Ok(StoredSecret {
                value: Zeroizing::new(value.clone()),
                binding: binding.clone(),
            }),
            None => Err(SecretError::NotFound),
        }
    }

    async fn put(&self, _r: &SecretLocator, _v: &StoredSecret) -> Result<u64, SecretError> {
        Err(SecretError::Denied)
    }

    async fn delete(&self, _r: &SecretLocator) -> Result<(), SecretError> {
        Err(SecretError::Denied)
    }
}

/// Injected DNS: an unknown host answers `NotFound` (which reads as `dns_failed`).
#[derive(Default)]
pub struct FixtureResolver {
    map: Mutex<HashMap<String, Vec<IpAddr>>>,
    lookups: Mutex<HashMap<String, usize>>,
}

impl FixtureResolver {
    pub fn set(&self, host: &str, ips: &[IpAddr]) {
        self.map
            .lock()
            .unwrap()
            .insert(host.to_string(), ips.to_vec());
    }

    pub fn lookups(&self, host: &str) -> usize {
        self.lookups.lock().unwrap().get(host).copied().unwrap_or(0)
    }
}

#[async_trait::async_trait]
impl Resolver for FixtureResolver {
    async fn lookup(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        *self
            .lookups
            .lock()
            .unwrap()
            .entry(host.to_string())
            .or_insert(0) += 1;
        match self.map.lock().unwrap().get(host) {
            Some(ips) => Ok(ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect()),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "unknown host",
            )),
        }
    }
}

/// Everything a plane is started from.
pub struct Fixtures {
    pub entries: Vec<CatalogEntry>,
    pub secrets: Arc<FixtureSecrets>,
    pub resolver: Arc<FixtureResolver>,
    pub ca_pem: Option<String>,
    pub service_policy: Option<ServicePolicy>,
    pub internal_ranges: Vec<Ipv4Net>,
    pub idle_timeout: Duration,
    pub keyring: KeyRing,
}

impl Default for Fixtures {
    fn default() -> Self {
        Self::new()
    }
}

fn creds(creds: &[&str]) -> Vec<CredentialId> {
    creds
        .iter()
        .map(|c| CredentialId((*c).to_string()))
        .collect()
}

impl Fixtures {
    pub fn new() -> Fixtures {
        Fixtures {
            entries: Vec::new(),
            secrets: Arc::new(FixtureSecrets::default()),
            resolver: Arc::new(FixtureResolver::default()),
            ca_pem: None,
            service_policy: None,
            internal_ranges: vec![
                "203.0.113.0/24".parse().unwrap(),
                "10.96.0.0/12".parse().unwrap(),
            ],
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            keyring: KeyRing::generate("k1"),
        }
    }

    pub fn token(&self, workload: &str, principal: &str, creds_: &[&str]) -> String {
        self.keyring
            .mint(
                workload,
                principal,
                &creds(creds_),
                Duration::from_secs(60),
                &kubeclaw_broker::ScopeClaim::Unscoped,
            )
            .unwrap()
    }

    /// A `broker-scoped` token (or an ordinary one for `ScopeClaim::Unscoped`).
    pub fn mint_scoped(
        &self,
        workload: &str,
        principal: &str,
        creds_: &[&str],
        claim: &kubeclaw_broker::ScopeClaim,
    ) -> String {
        let ttl = Duration::from_secs(60);
        match claim {
            kubeclaw_broker::ScopeClaim::Unscoped => self
                .keyring
                .mint(workload, principal, &creds(creds_), ttl, claim)
                .unwrap(),
            // A scoped token is a Job token: the Job id is the workload.
            kubeclaw_broker::ScopeClaim::Scoped { .. } => self
                .keyring
                .mint_job_with_services(
                    Uuid::from_u128(1),
                    principal,
                    &creds(creds_),
                    "",
                    &[],
                    ttl,
                    claim,
                )
                .unwrap(),
        }
    }

    /// `user_token` with a scope claim.
    pub fn user_token_scoped(
        &self,
        pri: Uuid,
        descs: &[SvcDescriptor],
        turn: &str,
        claim: &kubeclaw_broker::ScopeClaim,
    ) -> String {
        self.keyring
            .mint_user_credentials(
                "capability:crm",
                &pri.to_string(),
                descs,
                turn,
                Duration::from_secs(60),
                claim,
            )
            .unwrap()
    }

    pub fn tunnel_token(&self, workload: &str, principal: &str, creds_: &[&str]) -> String {
        self.keyring
            .mint_tunnel(workload, principal, &creds(creds_), Duration::from_secs(60))
            .unwrap()
    }

    pub fn user_token(&self, pri: Uuid, descs: &[SvcDescriptor], turn: &str) -> String {
        self.keyring
            .mint_user_credentials(
                "job-1",
                &pri.to_string(),
                descs,
                turn,
                Duration::from_secs(60),
                &kubeclaw_broker::ScopeClaim::Unscoped,
            )
            .unwrap()
    }
}

/// A scope claim over `targets` (the JSON array of the scope's `targets`) with a fresh root.
pub fn scoped_claim(targets: serde_json::Value) -> kubeclaw_broker::ScopeClaim {
    let scope = kubeclaw_broker::TargetScope::parse(&serde_json::json!({ "targets": targets }))
        .expect("the scope parses");
    kubeclaw_broker::ScopeClaim::Scoped {
        root: Uuid::new_v4(),
        scope: Arc::new(scope),
    }
}

/// The root of a scoped claim, as it is written on an audit line.
pub fn root_of(claim: &kubeclaw_broker::ScopeClaim) -> String {
    match claim {
        kubeclaw_broker::ScopeClaim::Scoped { root, .. } => root.to_string(),
        kubeclaw_broker::ScopeClaim::Unscoped => panic!("an unscoped claim has no root"),
    }
}

/// `e` with catalog request rules (`{allow?, deny?}`), parsed with the catalog limits.
pub fn with_requests(mut e: CatalogEntry, rules: serde_json::Value) -> CatalogEntry {
    e.requests = Some(
        kubeclaw_broker::scope::RequestRules::parse(
            &rules,
            &kubeclaw_broker::scope::RuleLimits::catalog(),
            "conformance entry",
        )
        .expect("the rules parse"),
    );
    e
}

fn entry(id: &str, destination: Destination) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination,
        scheme: UpstreamScheme::Http,
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    }
}

/// A plain-http `Host` entry dialling `up` on this host's address.
pub fn host_entry(
    id: &str,
    up: &Upstream,
    secret: Option<&str>,
    position: CredentialPosition,
) -> CatalogEntry {
    let mut e = entry(
        id,
        Destination::Host {
            host: local_ip().to_string(),
            port: up.port(),
        },
    );
    e.position = position;
    e.credential_ref = secret.map(|name| SecretRef {
        kind: "Secret".to_string(),
        name: name.to_string(),
        key: "token".to_string(),
    });
    e
}

/// A `Range` entry allowing exactly `up`'s address and port (`<local_ip>/32`).
pub fn range_entry(id: &str, up: &Upstream, position: CredentialPosition) -> CatalogEntry {
    let mut e = entry(
        id,
        Destination::Range {
            cidr: format!("{}/32", local_ip()),
            ports: vec![up.port()],
        },
    );
    e.position = position;
    e.credential_ref = Some(SecretRef {
        kind: "Secret".to_string(),
        name: "up-secret".to_string(),
        key: "token".to_string(),
    });
    e
}

/// A public entry; `open_local` lets it dial this host's address (`<local>/32` in `allow_private_cidrs`), which is
/// needed, and so set, only when that address is in private or shared space.
pub fn public_entry(id: &str, hosts: &[&str], ports: &[u16], open_local: bool) -> CatalogEntry {
    let local_is_private = kubeclaw_broker::dynamic::private_shared_space()
        .iter()
        .any(|n| n.contains(&local_ip()));
    let allow = if open_local && local_is_private {
        vec![format!("{}/32", local_ip()).parse().unwrap()]
    } else {
        vec![]
    };
    let mut e = entry(
        id,
        Destination::Public {
            public: PublicPolicy {
                hosts: hosts.iter().map(|h| (*h).to_string()).collect(),
                any_public: false,
                ports: ports.to_vec(),
                allow_private_cidrs: allow,
            },
        },
    );
    e.scheme = UpstreamScheme::Https;
    e
}

/// The operator's dynamic-service boundary: `*.acme.test` on `port`, opened to this host's address (`<local>/32`, only
/// when that address is private or shared space, as `public_entry` does).
pub fn dynamic_policy(port: u16) -> ServicePolicy {
    let local_is_private = kubeclaw_broker::dynamic::private_shared_space()
        .iter()
        .any(|n| n.contains(&local_ip()));
    let allow = if local_is_private {
        vec![format!("{}/32", local_ip()).parse().unwrap()]
    } else {
        vec![]
    };
    ServicePolicy {
        host_patterns: vec!["*.acme.test".to_string()],
        ports: vec![port],
        max_services_per_user: 20,
        allow_private_cidrs: allow,
    }
}

/// A user-owned service descriptor whose secret is the managed one keyed by its own id.
pub fn descriptor(
    owner: Uuid,
    svc: Uuid,
    host: &str,
    port: u16,
    position: ServicePosition,
) -> SvcDescriptor {
    SvcDescriptor {
        id: svc,
        owner: Some(owner),
        host: host.to_string(),
        port,
        path_prefix: String::new(),
        position,
        secret: SvcSecret::Managed {
            key: svc.to_string(),
        },
        template: false,
    }
}

/// Where the broker looks up the managed secret of a user's service.
pub fn managed_locator(owner: Uuid, svc: Uuid) -> SecretLocator {
    SecretLocator::Managed {
        owner: SecretOwner::User(owner),
        key: svc.to_string(),
    }
}

/// The `Proxy-Authorization` value `Basic base64(user:token)`.
pub fn basic_proxy_auth(user: &str, token: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{token}"))
    )
}

pub fn tcp_entry(id: &str, hosts: &[&str], cidrs: &[&str], ports: &[u16]) -> CatalogEntry {
    entry(
        id,
        Destination::Tcp {
            tcp: TcpPolicy {
                hosts: hosts.iter().map(|h| (*h).to_string()).collect(),
                cidrs: cidrs.iter().map(|c| c.parse().unwrap()).collect(),
                ports: ports.to_vec(),
            },
        },
    )
}

pub fn tunnel_entry(id: &str, host: &str, port: u16) -> CatalogEntry {
    entry(
        id,
        Destination::Tunnel {
            tunnel_host: host.to_string(),
            tunnel_port: port,
        },
    )
}

pub fn ws_entry(id: &str, up: &Upstream, secret: Option<&str>) -> CatalogEntry {
    let mut e = host_entry(id, up, secret, CredentialPosition::Header);
    e.websocket = true;
    e
}

/// A throwaway CA and one leaf certificate (DER, PKCS#8 key) for TLS upstreams.
pub struct Pki {
    pub ca_pem: String,
    pub leaf_der: Vec<u8>,
    pub key_der: Vec<u8>,
}

impl Pki {
    pub fn new(dns_names: &[&str], ip_sans: &[Ipv4Addr]) -> Pki {
        use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, SanType};
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "kubeclaw conformance egress ca");
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        let mut leaf_params = CertificateParams::new(
            dns_names
                .iter()
                .map(|n| (*n).to_string())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        for ip in ip_sans {
            leaf_params
                .subject_alt_names
                .push(SanType::IpAddress(IpAddr::V4(*ip)));
        }
        let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).unwrap();
        Pki {
            ca_pem: ca.pem(),
            leaf_der: leaf.der().to_vec(),
            key_der: leaf_key.serialize_der(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_replaces_underscores() {
        assert_eq!(
            slug("path_bearer_header_stamped"),
            "path-bearer-header-stamped"
        );
    }

    #[tokio::test]
    async fn fixture_secrets_distinguish_missing_from_unavailable() {
        let s = FixtureSecrets::default();
        s.put_file("n", "token", "v");
        let loc = SecretLocator::File {
            name: "n".into(),
            key: "token".into(),
        };
        let missing = SecretLocator::File {
            name: "n".into(),
            key: "other".into(),
        };
        assert_eq!(s.get(&loc).await.unwrap().value.as_str(), "v");
        assert!(matches!(s.get(&missing).await, Err(SecretError::NotFound)));
        s.set_unavailable(true);
        assert!(matches!(
            s.get(&loc).await,
            Err(SecretError::Unavailable(_))
        ));
        assert_eq!(s.reads(), 3);
    }

    #[tokio::test]
    async fn fixture_resolver_counts_lookups() {
        let r = FixtureResolver::default();
        r.set("a.test", &[IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))]);
        assert_eq!(r.lookup("a.test", 443).await.unwrap().len(), 1);
        assert!(r.lookup("b.test", 443).await.is_err());
        assert_eq!(r.lookups("a.test"), 1);
        assert_eq!(r.lookups("b.test"), 1);
        assert_eq!(r.lookups("c.test"), 0);
    }

    #[test]
    fn local_ip_failure_message_is_the_single_documented_line() {
        assert_eq!(
            NO_IFACE_MSG,
            "conformance-egress needs one outbound-routable non-loopback IPv4 interface (UDP connect to 8.8.8.8:80 failed)"
        );
    }
}
