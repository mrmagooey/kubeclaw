//! Unit tests of the public and tcp CONNECT decision. Each asserts the `Verdict` and the `tunnel_audit` line it emitted;
//! refusals audit under `entry=unknown`, so lines are selected by the (unique per test) principal.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use base64::Engine;

use super::super::{
    testkit, Allow, CapKind, DecisionCtx, Deny, DenyBody, Mode, RequestMeta, Route, Scheme,
    TimeoutClass, Verdict,
};
use crate::catalog::{
    CatalogEntry, CredentialId, CredentialPosition, Destination, PublicPolicy, TcpPolicy,
};
use crate::connect::{Resolver, MAX_PUBLIC_CONNECTS_PER_PRINCIPAL};
use crate::egress_report::Reason;
use crate::secrets::{SecretError, SecretLocator, SecretStore, StoredSecret};
use crate::token::KeyRing;

#[derive(Default)]
struct MapResolver {
    map: Mutex<HashMap<String, Vec<IpAddr>>>,
}

impl MapResolver {
    fn with(pairs: &[(&str, &[&str])]) -> Arc<MapResolver> {
        let r = MapResolver::default();
        for (host, ips) in pairs {
            r.map.lock().unwrap().insert(
                host.to_string(),
                ips.iter().map(|ip| ip.parse().unwrap()).collect(),
            );
        }
        Arc::new(r)
    }
}

#[async_trait::async_trait]
impl Resolver for MapResolver {
    async fn lookup(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        if host.parse::<IpAddr>().is_ok() {
            panic!("a literal authority must not be resolved (looked up {host})");
        }
        self.map
            .lock()
            .unwrap()
            .get(host)
            .map(|ips| ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown host"))
    }
}

struct NoStore;

#[async_trait::async_trait]
impl SecretStore for NoStore {
    async fn get(&self, _r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        Err(SecretError::Denied)
    }

    async fn put(&self, _r: &SecretLocator, _v: &StoredSecret) -> Result<u64, SecretError> {
        Err(SecretError::Denied)
    }

    async fn delete(&self, _r: &SecretLocator) -> Result<(), SecretError> {
        Err(SecretError::Denied)
    }
}

fn entry(id: &str, destination: Destination) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination,
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    }
}

fn public(id: &str, hosts: &[&str], allow: &[&str]) -> CatalogEntry {
    entry(
        id,
        Destination::Public {
            public: PublicPolicy {
                hosts: hosts.iter().map(|h| h.to_string()).collect(),
                any_public: false,
                ports: vec![443],
                allow_private_cidrs: allow.iter().map(|c| c.parse().unwrap()).collect(),
            },
        },
    )
}

fn tcp(id: &str, hosts: &[&str], cidrs: &[&str]) -> CatalogEntry {
    entry(
        id,
        Destination::Tcp {
            tcp: TcpPolicy {
                hosts: hosts.iter().map(|h| h.to_string()).collect(),
                cidrs: cidrs.iter().map(|c| c.parse().unwrap()).collect(),
                ports: vec![22],
            },
        },
    )
}

struct Rig {
    state: Arc<crate::proxy::AppState>,
    ring: KeyRing,
}

fn rig(entries: Vec<CatalogEntry>, answers: &[(&str, &[&str])]) -> Rig {
    let _ = crate::proxy::LOG_LINES.get_or_init(Default::default);
    let ring = KeyRing::generate("k1");
    let state = testkit::state_with_ranges(
        entries,
        &["10.96.0.0/12".parse().unwrap()],
        ring.clone(),
        MapResolver::with(answers),
        Arc::new(NoStore),
    );
    Rig { state, ring }
}

fn tok(rig: &Rig, sub: &str, ids: &[&str]) -> String {
    let creds: Vec<CredentialId> = ids.iter().map(|c| CredentialId((*c).to_string())).collect();
    rig.ring
        .mint(
            "job-1",
            sub,
            &creds,
            Duration::from_secs(60),
            &crate::ScopeClaim::Unscoped,
        )
        .unwrap()
}

fn basic(token: &str) -> HeaderValue {
    let raw = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("kubeclaw:{token}"))
    );
    HeaderValue::from_str(&raw).unwrap()
}

fn meta(authority: &str, headers: &[(HeaderName, HeaderValue)]) -> RequestMeta {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        map.insert(k.clone(), v.clone());
    }
    RequestMeta {
        mode: Mode::Connect,
        method: Method::CONNECT,
        target: authority.to_string(),
        headers: map,
        body: None,
        peer: None,
    }
}

fn token_header(t: &str) -> (HeaderName, HeaderValue) {
    (
        HeaderName::from_static("x-kubeclaw-token"),
        HeaderValue::from_str(t).unwrap(),
    )
}

async fn run(rig: &Rig, authority: &str, headers: &[(HeaderName, HeaderValue)]) -> Verdict {
    super::super::decide(&DecisionCtx::new(&rig.state), meta(authority, headers)).await
}

fn deny(v: Verdict) -> Deny {
    match v {
        Verdict::Deny(d) => d,
        Verdict::Allow(a) => panic!("expected a Deny, got {a:?}"),
    }
}

fn allow(v: Verdict) -> Box<Allow> {
    match v {
        Verdict::Allow(a) => a,
        Verdict::Deny(d) => panic!("expected an Allow, got {d:?}"),
    }
}

fn lines_for(needle: &str) -> Vec<String> {
    crate::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains("tunnel_audit ") && l.contains(needle))
        .cloned()
        .collect()
}

const GOOD: &[(&str, &[&str])] = &[("api.pc.test", &["93.184.216.34"])];

#[tokio::test]
async fn pc_allow_picks_first_candidate_with_survivor() {
    // `a` needs 10.96.0.9 re-allowed and does not have it; `b` allows it.
    let r = rig(
        vec![
            public("pc-a", &["api.pc1.test"], &[]),
            public("pc-b", &["api.pc1.test"], &["192.168.5.0/24"]),
        ],
        &[("api.pc1.test", &["192.168.5.9"])],
    );
    let t = tok(&r, "pc-first", &["pc-a", "pc-b"]);
    let a = allow(run(&r, "API.pc1.test.:443", &[token_header(&t)]).await);
    assert_eq!(a.route, Route::PublicConnect);
    assert_eq!(a.scheme, Scheme::Tcp);
    assert_eq!(a.timeout, TimeoutClass::Public);
    assert_eq!(a.entry_id, "pc-b");
    assert_eq!(a.audit.entry_label, "pc-b");
    assert_eq!(a.audit.kind, "public");
    assert_eq!(a.audit.dest, "192.168.5.9:443");
    assert_eq!(a.authority, "api.pc1.test:443");
    assert_eq!(
        a.dial,
        vec!["192.168.5.9:443".parse::<SocketAddr>().unwrap()]
    );
    assert_eq!(a.actor.as_ref().unwrap().principal, "pc-first");
    let cap = a.cap.as_ref().expect("a slot");
    assert_eq!(cap.kind, CapKind::PublicConnect);
    assert_eq!(cap.key, "pc-b\npc-first");
    // The allowed and dial lines belong to the data plane.
    assert!(lines_for(" principal=pc-first ").is_empty());
}

#[tokio::test]
async fn pc_token_header_beats_proxy_authorization() {
    let r = rig(vec![public("pc-h", &["api.pc.test"], &[])], GOOD);
    let good = tok(&r, "pc-hdr", &["pc-h"]);
    let both = [
        token_header(&good),
        (header::PROXY_AUTHORIZATION, basic("not.a.jwt")),
    ];
    assert!(matches!(
        run(&r, "api.pc.test:443", &both).await,
        Verdict::Allow(_)
    ));
    // The other way round: a bad header wins over a good Proxy-Authorization.
    let both = [
        token_header("not.a.jwt"),
        (header::PROXY_AUTHORIZATION, basic(&good)),
    ];
    let d = deny(run(&r, "api.pc.test:443", &both).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::InvalidToken);
}

#[tokio::test]
async fn pc_basic_credential_token_after_first_colon_user_ignored() {
    let r = rig(vec![public("pc-b1", &["api.pc.test"], &[])], GOOD);
    let t = tok(&r, "pc-basic", &["pc-b1"]);
    // A user with a colon in it is not special: the token is everything after the first colon.
    let raw = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("any-user:{t}"))
    );
    let headers = [(
        header::PROXY_AUTHORIZATION,
        HeaderValue::from_str(&raw).unwrap(),
    )];
    assert!(matches!(
        run(&r, "api.pc.test:443", &headers).await,
        Verdict::Allow(_)
    ));
}

#[tokio::test]
async fn pc_no_credential_407_with_challenge_header() {
    let r = rig(vec![public("pc-n", &["api.pc.test"], &[])], GOOD);
    let d = deny(run(&r, "api.pc.test:443", &[]).await);
    assert_eq!(d.status, StatusCode::PROXY_AUTHENTICATION_REQUIRED);
    assert_eq!(d.body, DenyBody::Empty);
    assert_eq!(d.reason, Reason::NoCredential);
    assert_eq!(
        d.headers,
        vec![(
            header::PROXY_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"kubeclaw\"")
        )]
    );
    let lines = lines_for(" host=api.pc.test:443 ");
    assert!(
        lines.iter().any(|l| l.ends_with(
            "kind=public principal=anonymous workload=- entry=unknown host=api.pc.test:443 dest=- decision=denied reason=no_credential"
        )),
        "{lines:?}"
    );
}

#[tokio::test]
async fn pc_invalid_token_403_and_tunnel_token_404() {
    let r = rig(vec![public("pc-i", &["api.pc.test"], &[])], GOOD);
    let d = deny(run(&r, "api.pc.test:443", &[token_header("not.a.jwt")]).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.body, DenyBody::Empty);
    assert_eq!(d.reason, Reason::InvalidToken);
    assert!(d.headers.is_empty());
    let creds = [CredentialId("pc-i".to_string())];
    let tunnel = r
        .ring
        .mint_tunnel("w", "channel:x", &creds, Duration::from_secs(60))
        .unwrap();
    let d = deny(run(&r, "api.pc.test:443", &[token_header(&tunnel)]).await);
    assert_eq!(d.status, StatusCode::NOT_FOUND);
    assert_eq!(d.body, DenyBody::Empty);
    let lines = lines_for(" dest=api.pc.test:443 ");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        lines[0],
        "kubeclaw-broker: tunnel_audit event=connect principal=anonymous workload=- entry=unknown dest=api.pc.test:443 decision=denied reason=invalid_token"
    );
}

#[tokio::test]
async fn pc_literal_ip_only_tcp_entries_admit() {
    let r = rig(
        vec![
            public("pc-lp", &["api.pc.test"], &[]),
            tcp("pc-lt", &["db.pc.test"], &["198.51.100.0/24"]),
        ],
        &[],
    );
    // The token names only the public entry: the literal is refused, audited as tcp.
    let only_public = tok(&r, "pc-lit-p", &["pc-lp"]);
    let d = deny(run(&r, "198.51.100.9:22", &[token_header(&only_public)]).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::NotAdmitted);
    let lines = lines_for(" principal=pc-lit-p ");
    assert!(
        lines[0].contains(
            "kind=tcp principal=pc-lit-p workload=job-1 entry=unknown host=198.51.100.9:22 dest=- "
        ),
        "{lines:?}"
    );
    // The token naming the tcp entry: admitted with no lookup, kind=tcp.
    let with_tcp = tok(&r, "pc-lit-t", &["pc-lt"]);
    let a = allow(run(&r, "198.51.100.9:22", &[token_header(&with_tcp)]).await);
    assert_eq!(a.entry_id, "pc-lt");
    assert_eq!(a.audit.kind, "tcp");
    assert_eq!(
        a.dial,
        vec!["198.51.100.9:22".parse::<SocketAddr>().unwrap()]
    );
}

#[tokio::test]
async fn pc_bad_host_403_not_admitted() {
    let r = rig(vec![public("pc-bh", &["api.pc.test"], &[])], GOOD);
    let t = tok(&r, "pc-badhost", &["pc-bh"]);
    for authority in [
        "127.1:443",
        "0x7f.0.0.1:443",
        "localhost:443",
        "api.pc.test..:443",
    ] {
        let d = deny(run(&r, authority, &[token_header(&t)]).await);
        assert_eq!(d.status, StatusCode::FORBIDDEN, "{authority}");
        assert_eq!(d.reason, Reason::NotAdmitted, "{authority}");
        assert_eq!(d.body, DenyBody::Empty);
    }
    let lines = lines_for(" principal=pc-badhost ");
    assert!(
        lines
            .iter()
            .all(|l| l.contains("kind=public ") && l.ends_with("reason=not_admitted")),
        "{lines:?}"
    );
    assert_eq!(lines.len(), 4);
    assert_eq!(r.state.public_connect_concurrency.tracked_keys(), 0);
}

#[tokio::test]
async fn pc_no_candidate_403_not_admitted() {
    let r = rig(vec![public("pc-nc", &["api.pc.test"], &[])], GOOD);
    // Port outside the entry's ports, and a credential naming another entry.
    let t = tok(&r, "pc-nocand", &["pc-nc"]);
    let d = deny(run(&r, "api.pc.test:9999", &[token_header(&t)]).await);
    assert_eq!(
        (d.status, d.reason),
        (StatusCode::FORBIDDEN, Reason::NotAdmitted)
    );
    let other = tok(&r, "pc-nocand2", &["elsewhere"]);
    let d = deny(run(&r, "api.pc.test:443", &[token_header(&other)]).await);
    assert_eq!(
        (d.status, d.reason),
        (StatusCode::FORBIDDEN, Reason::NotAdmitted)
    );
    let lines = lines_for(" principal=pc-nocand ");
    assert!(
        lines[0].ends_with("host=api.pc.test:9999 dest=- decision=denied reason=not_admitted"),
        "{lines:?}"
    );
}

#[tokio::test]
async fn pc_lookup_failure_403_dns_failed() {
    let r = rig(vec![public("pc-df", &["api.pc2.test"], &[])], &[]);
    let t = tok(&r, "pc-dns", &["pc-df"]);
    let d = deny(run(&r, "api.pc2.test:443", &[token_header(&t)]).await);
    assert_eq!(
        (d.status, d.reason),
        (StatusCode::FORBIDDEN, Reason::DnsFailed)
    );
    assert_eq!(d.body, DenyBody::Empty);
    let lines = lines_for(" principal=pc-dns ");
    assert!(
        lines[0].ends_with("host=api.pc2.test:443 dest=- decision=denied reason=dns_failed"),
        "{lines:?}"
    );
}

#[tokio::test]
async fn pc_all_denied_403_deny_list() {
    let r = rig(
        vec![public("pc-dl", &["api.pc3.test"], &[])],
        &[("api.pc3.test", &["10.96.5.5", "127.0.0.1"])],
    );
    let t = tok(&r, "pc-deny", &["pc-dl"]);
    let d = deny(run(&r, "api.pc3.test:443", &[token_header(&t)]).await);
    assert_eq!(
        (d.status, d.reason),
        (StatusCode::FORBIDDEN, Reason::DenyList)
    );
    let lines = lines_for(" principal=pc-deny ");
    assert!(
        lines[0].ends_with("dest=- decision=denied reason=deny_list"),
        "{lines:?}"
    );
    assert_eq!(r.state.public_connect_concurrency.tracked_keys(), 0);
}

#[tokio::test]
async fn pc_all_ipv6_403_not_ipv4() {
    let r = rig(
        vec![public("pc-v6", &["api.pc4.test"], &[])],
        &[("api.pc4.test", &["2001:db8::1"])],
    );
    let t = tok(&r, "pc-six", &["pc-v6"]);
    let d = deny(run(&r, "api.pc4.test:443", &[token_header(&t)]).await);
    assert_eq!(
        (d.status, d.reason),
        (StatusCode::FORBIDDEN, Reason::NotIpv4)
    );
    let lines = lines_for(" principal=pc-six ");
    assert!(
        lines[0].ends_with("dest=- decision=denied reason=not_ipv4"),
        "{lines:?}"
    );
}

#[tokio::test]
async fn pc_mixed_answer_dials_first_survivor_only() {
    let r = rig(
        vec![public("pc-mx", &["api.pc5.test"], &[])],
        &[(
            "api.pc5.test",
            &["10.96.5.5", "2001:db8::1", "93.184.216.34", "93.184.216.35"],
        )],
    );
    let t = tok(&r, "pc-mixed", &["pc-mx"]);
    let a = allow(run(&r, "api.pc5.test:443", &[token_header(&t)]).await);
    assert_eq!(
        a.dial,
        vec!["93.184.216.34:443".parse::<SocketAddr>().unwrap()]
    );
}

#[tokio::test]
async fn pc_cap_32_per_entry_and_principal_503() {
    let r = rig(vec![public("pc-cap", &["api.pc.test"], &[])], GOOD);
    let t = tok(&r, "pc-capped", &["pc-cap"]);
    let mut held = Vec::new();
    for _ in 0..MAX_PUBLIC_CONNECTS_PER_PRINCIPAL {
        held.push(allow(run(&r, "api.pc.test:443", &[token_header(&t)]).await));
    }
    let d = deny(run(&r, "api.pc.test:443", &[token_header(&t)]).await);
    assert_eq!(d.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(d.body, DenyBody::Empty);
    assert_eq!(d.reason, Reason::CapReached);
    let lines = lines_for(" principal=pc-capped ");
    assert!(
        lines[0].ends_with(
            "entry=pc-cap host=api.pc.test:443 dest=93.184.216.34:443 decision=denied reason=cap_reached"
        ),
        "{lines:?}"
    );
    // Another principal has its own 32.
    let other = tok(&r, "pc-capped-2", &["pc-cap"]);
    assert!(matches!(
        run(&r, "api.pc.test:443", &[token_header(&other)]).await,
        Verdict::Allow(_)
    ));
}

#[tokio::test]
async fn pc_permit_released_when_verdict_dropped() {
    let r = rig(vec![public("pc-rel", &["api.pc.test"], &[])], GOOD);
    let t = tok(&r, "pc-release", &["pc-rel"]);
    let a = allow(run(&r, "api.pc.test:443", &[token_header(&t)]).await);
    assert_eq!(r.state.public_connect_concurrency.tracked_keys(), 1);
    drop(a);
    assert_eq!(r.state.public_connect_concurrency.tracked_keys(), 0);
}

#[tokio::test]
async fn pc_cluster_is_tcp_public_and_the_capped_503_is_labelled_with_the_entry() {
    use super::super::{metrics_entry, Cluster};
    let r = rig(vec![public("pc-mc", &["api.pc.test"], &[])], GOOD);
    let ctx = DecisionCtx::new(&r.state);
    let t = tok(&r, "pc-metrics", &["pc-mc"]);
    let headers = [token_header(&t)];
    let mut held = Vec::new();
    for _ in 0..MAX_PUBLIC_CONNECTS_PER_PRINCIPAL {
        let m = meta("api.pc.test:443", &headers);
        let v = super::super::decide(&ctx, m.clone()).await;
        assert_eq!(metrics_entry(&ctx, &m, &v), "pc-mc");
        let a = allow(v);
        assert_eq!(Cluster::of(&a), Cluster::TcpPublic);
        held.push(a);
    }
    let m = meta("api.pc.test:443", &headers);
    let v = super::super::decide(&ctx, m.clone()).await;
    assert_eq!(deny_status(&v), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(metrics_entry(&ctx, &m, &v), "pc-mc");
    // A refusal that chose no entry (no token) is `none`.
    let m = meta("api.pc.test:443", &[]);
    let v = super::super::decide(&ctx, m.clone()).await;
    assert_eq!(metrics_entry(&ctx, &m, &v), "none");
}

fn deny_status(v: &Verdict) -> StatusCode {
    match v {
        Verdict::Deny(d) => d.status,
        Verdict::Allow(a) => panic!("expected a Deny, got {a:?}"),
    }
}

const SCOPE_ROOT: &str = "3f2b6d1e-8a54-4c1f-9d57-0a1b2c3d4e5f";

fn scoped_tok(rig: &Rig, ids: &[&str], targets: serde_json::Value) -> String {
    let scope = crate::TargetScope::parse(&serde_json::json!({ "targets": targets })).unwrap();
    let creds: Vec<CredentialId> = ids.iter().map(|c| CredentialId((*c).to_string())).collect();
    rig.ring
        .mint_job_with_services(
            uuid::Uuid::from_u128(1),
            "user:alice",
            &creds,
            "",
            &[],
            Duration::from_secs(60),
            &crate::ScopeClaim::Scoped {
                root: SCOPE_ROOT.parse().unwrap(),
                scope: Arc::new(scope),
            },
        )
        .unwrap()
}

/// The `scope_root=` lines of one requested `host:port`.
fn scoped_lines(hp: &str) -> Vec<String> {
    lines_for(&format!(" host={hp} "))
        .into_iter()
        .filter(|l| l.contains("scope_root="))
        .collect()
}

#[tokio::test]
async fn a_scoped_connect_inside_the_scope_is_allowed_and_outside_is_refused() {
    let _s = super::super::REFUSAL_SERIAL.lock().await;
    let r = rig(
        vec![public("pc-in", &["api.pc.test", "other.pc.test"], &[])],
        &[
            ("api.pc.test", &["93.184.216.34"]),
            ("other.pc.test", &["93.184.216.35"]),
        ],
    );
    let t = scoped_tok(
        &r,
        &["pc-in"],
        serde_json::json!([{"host": "api.pc.test", "ports": [443]}]),
    );
    let a = allow(run(&r, "api.pc.test:443", &[token_header(&t)]).await);
    assert_eq!(a.dial, vec!["93.184.216.34:443".parse().unwrap()]);
    assert_eq!(a.entry_id, "pc-in");
    assert!(a.is_scoped());
    let wrong_port = scoped_tok(
        &r,
        &["pc-in"],
        serde_json::json!([{"host": "api.pc.test", "ports": [8443]}]),
    );
    for (token, authority, why) in [
        (&t, "other.pc.test:443", "name outside"),
        (&wrong_port, "api.pc.test:443", "port outside"),
    ] {
        let d = deny(run(&r, authority, &[token_header(token)]).await);
        assert_eq!(d.status, StatusCode::FORBIDDEN, "{why}");
        assert_eq!(d.body, DenyBody::Empty, "{why}");
        assert_eq!(d.reason, Reason::OutOfScope, "{why}");
    }
}

#[tokio::test]
async fn a_target_with_requests_needs_connect_for_connect() {
    let _s = super::super::REFUSAL_SERIAL.lock().await;
    let r = rig(
        vec![public("pc-rq", &["rq.pc.test"], &[])],
        &[("rq.pc.test", &["93.184.216.34"])],
    );
    let rules = serde_json::json!({"allow": [{"methods": ["GET"], "path": "/**"}]});
    let without = scoped_tok(
        &r,
        &["pc-rq"],
        serde_json::json!([{"host": "rq.pc.test", "ports": [443], "requests": rules}]),
    );
    let d = deny(run(&r, "rq.pc.test:443", &[token_header(&without)]).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.body, DenyBody::Empty);
    assert_eq!(d.reason, Reason::OutOfScope);
    let with = scoped_tok(
        &r,
        &["pc-rq"],
        serde_json::json!([{"host": "rq.pc.test", "ports": [443], "requests": rules, "connect": true}]),
    );
    let a = allow(run(&r, "rq.pc.test:443", &[token_header(&with)]).await);
    assert_eq!(
        a.dial,
        vec!["93.184.216.34:443".parse().unwrap()],
        "rules are not applied to a CONNECT"
    );
}

#[tokio::test]
async fn public_path_host_and_connect_authority_are_canonicalised() {
    let _s = super::super::REFUSAL_SERIAL.lock().await;
    let r = rig(
        vec![public("pc-cn", &["api.pc.test"], &[])],
        &[("api.pc.test", &["93.184.216.34"])],
    );
    let t = scoped_tok(
        &r,
        &["pc-cn"],
        serde_json::json!([{"host": "API.pc.test", "ports": [443]}]),
    );
    for authority in ["API.PC.test.:443", "api.pc.test:443", "Api.Pc.Test:443"] {
        let a = allow(run(&r, authority, &[token_header(&t)]).await);
        assert_eq!(
            a.dial,
            vec!["93.184.216.34:443".parse().unwrap()],
            "{authority}"
        );
    }
}

#[tokio::test]
async fn connect_cidr_filters_candidates_before_the_pick() {
    let _s = super::super::REFUSAL_SERIAL.lock().await;
    let r = rig(
        vec![public("pc-cf", &["db.pc.test"], &[])],
        &[
            ("db.pc.test", &["93.184.216.34", "198.51.100.7"]),
            ("away.pc.test", &["93.184.216.34"]),
        ],
    );
    let t = scoped_tok(
        &r,
        &["pc-cf"],
        serde_json::json!([{"cidr": "198.51.100.0/24", "ports": [443]}]),
    );
    let a = allow(run(&r, "db.pc.test:443", &[token_header(&t)]).await);
    assert_eq!(
        a.dial,
        vec!["198.51.100.7:443".parse().unwrap()],
        "the first answer is outside and is not picked"
    );
    // Every answer outside: out_of_scope, empty body, `-` dest.
    let r2 = rig(
        vec![public("pc-cg", &["db.pc.test"], &[])],
        &[("db.pc.test", &["93.184.216.34", "93.184.216.35"])],
    );
    let t = scoped_tok(
        &r2,
        &["pc-cg"],
        serde_json::json!([{"cidr": "198.51.100.0/24", "ports": [443]}]),
    );
    let d = deny(run(&r2, "db.pc.test:443", &[token_header(&t)]).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.body, DenyBody::Empty);
    assert_eq!(d.reason, Reason::OutOfScope);
    let lines = scoped_lines("db.pc.test:443");
    let line = lines.last().expect("a scoped refusal line");
    assert!(
        line.contains(" dest=- ") && line.contains("reason=out_of_scope scope_root="),
        "{line}"
    );
}

#[tokio::test]
async fn a_literal_connect_is_checked_against_cidr_targets() {
    let _s = super::super::REFUSAL_SERIAL.lock().await;
    let r = rig(vec![tcp("pc-lt", &[], &["93.184.216.0/24"])], &[]);
    let inside = scoped_tok(
        &r,
        &["pc-lt"],
        serde_json::json!([{"cidr": "93.184.216.0/24", "ports": [22]}]),
    );
    let a = allow(run(&r, "93.184.216.34:22", &[token_header(&inside)]).await);
    assert_eq!(a.dial, vec!["93.184.216.34:22".parse().unwrap()]);
    let outside = scoped_tok(
        &r,
        &["pc-lt"],
        serde_json::json!([{"cidr": "198.51.100.0/24", "ports": [22]}]),
    );
    let d = deny(run(&r, "93.184.216.34:22", &[token_header(&outside)]).await);
    assert_eq!(d.reason, Reason::OutOfScope);
    assert_eq!(d.body, DenyBody::Empty);
    let wrong_port = scoped_tok(
        &r,
        &["pc-lt"],
        serde_json::json!([{"cidr": "93.184.216.0/24", "ports": [2222]}]),
    );
    let d = deny(run(&r, "93.184.216.34:22", &[token_header(&wrong_port)]).await);
    assert_eq!(d.reason, Reason::OutOfScope);
}

#[tokio::test]
async fn a_missing_connect_port_is_out_of_scope() {
    let _s = super::super::REFUSAL_SERIAL.lock().await;
    let r = rig(
        vec![public("pc-mp", &["api.pc.test"], &[])],
        &[("api.pc.test", &["93.184.216.34"])],
    );
    let t = scoped_tok(&r, &["pc-mp"], serde_json::json!([{"host": "api.pc.test"}]));
    let d = deny(run(&r, "api.pc.test", &[token_header(&t)]).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.body, DenyBody::Empty);
    assert_eq!(d.reason, Reason::OutOfScope);
    // An unscoped token keeps the old answer for an authority without a port.
    let u = tok(&r, "user:alice", &["pc-mp"]);
    let d = deny(run(&r, "api.pc.test", &[token_header(&u)]).await);
    assert_eq!(d.status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn unscoped_connect_decisions_are_unchanged() {
    let r = rig(
        vec![public("pc-un", &["api.pc.test"], &[])],
        &[("api.pc.test", &["93.184.216.34"])],
    );
    let u = tok(&r, "user:unscoped-connect", &["pc-un"]);
    let a = allow(run(&r, "api.pc.test:443", &[token_header(&u)]).await);
    assert_eq!(a.dial, vec!["93.184.216.34:443".parse().unwrap()]);
    assert!(!a.is_scoped());
    let d = deny(run(&r, "unknown.pc.test:443", &[token_header(&u)]).await);
    assert_eq!(d.reason, Reason::NotAdmitted);
    assert!(lines_for("principal=user:unscoped-connect")
        .iter()
        .all(|l| !l.contains("scope_root=")));
}

/// A catalog entry with `requests` is path-mode only: a CONNECT has no path, so it is never offered that entry. This
/// holds for an unscoped token and a scoped one; a rule-less entry still tunnels.
#[tokio::test]
async fn a_public_entry_with_requests_is_not_reachable_by_connect() {
    let _s = super::super::REFUSAL_SERIAL.lock().await;
    let mut ruled = public("pc-ruled", &["ruled.pc.test"], &[]);
    ruled.requests = Some(
        crate::scope::RequestRules::parse(
            &serde_json::json!({"deny": [{"methods": ["*"], "path": "/admin/**"}]}),
            &crate::scope::RuleLimits::catalog(),
            "test entry",
        )
        .unwrap(),
    );
    let r = rig(
        vec![ruled, public("pc-plain", &["plain.pc.test"], &[])],
        &[
            ("ruled.pc.test", &["93.184.216.34"]),
            ("plain.pc.test", &["93.184.216.35"]),
        ],
    );
    let unscoped = tok(&r, "user:alice", &["pc-ruled", "pc-plain"]);
    let d = deny(run(&r, "ruled.pc.test:443", &[token_header(&unscoped)]).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::NotAdmitted);
    let a = allow(run(&r, "plain.pc.test:443", &[token_header(&unscoped)]).await);
    assert_eq!(a.entry_id, "pc-plain");
    let scoped = scoped_tok(
        &r,
        &["pc-ruled"],
        serde_json::json!([{"host": "ruled.pc.test", "ports": [443]}]),
    );
    let d = deny(run(&r, "ruled.pc.test:443", &[token_header(&scoped)]).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
}
