//! Unit tests of the tunnel CONNECT decision. Each asserts the `Verdict` and the `tunnel_audit` line it emitted.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};

use super::super::{
    testkit, Allow, CapKind, DecisionCtx, Deny, DenyBody, Mode, RequestMeta, Route, Scheme,
    TimeoutClass, Verdict,
};
use crate::catalog::{Catalog, CredentialId};
use crate::connect::{Resolver, MAX_TUNNELS_PER_ENTRY};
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
        self.map
            .lock()
            .unwrap()
            .get(host)
            .map(|ips| ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown host"))
    }
}

/// A tunnel never reads a secret.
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

struct Rig {
    state: Arc<crate::proxy::AppState>,
    ring: KeyRing,
}

fn rig(entry_id: &str, host: &str, answers: &[(&str, &[&str])]) -> Rig {
    let _ = crate::proxy::LOG_LINES.get_or_init(Default::default);
    let entries = vec![serde_json::json!({
        "id": entry_id,
        "tunnel_host": host,
        "tunnel_port": 5432,
    })];
    let catalog = Catalog::from_json(&serde_json::json!({ "entries": entries })).unwrap();
    let ring = KeyRing::generate("k1");
    let state = testkit::state_with_ranges(
        catalog.entries,
        &["10.96.0.0/12".parse().unwrap()],
        ring.clone(),
        MapResolver::with(answers),
        Arc::new(NoStore),
    );
    Rig { state, ring }
}

fn creds(ids: &[&str]) -> Vec<CredentialId> {
    ids.iter().map(|c| CredentialId((*c).to_string())).collect()
}

fn tunnel_token(rig: &Rig, ids: &[&str]) -> String {
    rig.ring
        .mint_tunnel("job-1", "user:alice", &creds(ids), Duration::from_secs(60))
        .unwrap()
}

fn meta(authority: &str, token: Option<&str>) -> RequestMeta {
    let mut headers = HeaderMap::new();
    if let Some(t) = token {
        headers.insert(
            HeaderName::from_static("x-kubeclaw-token"),
            HeaderValue::from_str(t).unwrap(),
        );
    }
    RequestMeta {
        mode: Mode::Connect,
        method: Method::CONNECT,
        target: authority.to_string(),
        headers,
        body: None,
        peer: None,
    }
}

async fn run(rig: &Rig, m: RequestMeta) -> Verdict {
    super::super::decide(&DecisionCtx::new(&rig.state), m).await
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

fn audit_lines(entry: &str) -> Vec<String> {
    let needle = format!(" entry={entry} ");
    crate::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains("tunnel_audit ") && l.contains(&needle))
        .cloned()
        .collect()
}

const GOOD: &[(&str, &[&str])] = &[("db.t.test", &["93.184.216.34"])];

#[tokio::test]
async fn tunnel_allow_pins_one_address_and_takes_cap() {
    let r = rig("t-ok", "db.t.test", GOOD);
    let t = tunnel_token(&r, &["t-ok"]);
    let a = allow(run(&r, meta("DB.t.test.:5432", Some(&t))).await);
    assert_eq!(a.route, Route::Tunnel);
    assert_eq!(a.scheme, Scheme::Tcp);
    assert_eq!(a.timeout, TimeoutClass::None);
    assert_eq!(a.dial, vec!["93.184.216.34:5432".parse().unwrap()]);
    assert_eq!(a.entry_id, "t-ok");
    assert_eq!(a.audit.dest, "93.184.216.34:5432");
    assert!(a.set_headers.is_empty() && a.remove_headers.is_empty());
    assert_eq!(a.actor.as_ref().unwrap().principal, "user:alice");
    let cap = a.cap.as_ref().expect("a slot");
    assert_eq!(cap.kind, CapKind::Tunnel);
    assert_eq!(cap.key, "t-ok");
    assert_eq!(r.state.tunnel_concurrency.tracked_keys(), 1);
    // The allowed and dial lines belong to the data plane.
    assert!(audit_lines("t-ok").is_empty());
}

#[tokio::test]
async fn tunnel_proxy_authorization_is_ignored() {
    let r = rig("t-pa", "db.t.test", GOOD);
    let t = tunnel_token(&r, &["t-pa"]);
    let mut m = meta("db.t.test:5432", None);
    m.headers.insert(
        header::PROXY_AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {t}")).unwrap(),
    );
    let d = deny(run(&r, m).await);
    assert_eq!(d.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.state.tunnel_concurrency.tracked_keys(), 0);
}

#[tokio::test]
async fn tunnel_no_token_401_empty_body_anon_audit() {
    let r = rig("t-none", "db.t.test", GOOD);
    let d = deny(run(&r, meta("db.t.test:5432", None)).await);
    assert_eq!(d.status, StatusCode::UNAUTHORIZED);
    assert_eq!(d.body, DenyBody::Empty);
    assert_eq!(d.reason, Reason::NoCredential);
    let lines = audit_lines("t-none");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        lines[0],
        "kubeclaw-broker: tunnel_audit event=connect principal=anonymous workload=- entry=t-none dest=db.t.test:5432 decision=denied reason=no_credential"
    );
}

#[tokio::test]
async fn tunnel_broker_typ_token_403() {
    let r = rig("t-typ", "db.t.test", GOOD);
    let broker = r
        .ring
        .mint(
            "job-1",
            "user:alice",
            &creds(&["t-typ"]),
            Duration::from_secs(60),
            &crate::ScopeClaim::Unscoped,
        )
        .unwrap();
    let d = deny(run(&r, meta("db.t.test:5432", Some(&broker))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.body, DenyBody::Empty);
    assert_eq!(d.reason, Reason::InvalidToken);
    let lines = audit_lines("t-typ");
    assert!(
        lines[0].contains("principal=anonymous workload=- entry=t-typ dest=db.t.test:5432 decision=denied reason=invalid_token"),
        "{lines:?}"
    );
}

#[tokio::test]
async fn tunnel_token_for_other_entry_403() {
    let r = rig("t-other", "db.t.test", GOOD);
    let t = tunnel_token(&r, &["something-else"]);
    let d = deny(run(&r, meta("db.t.test:5432", Some(&t))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.body, DenyBody::Empty);
    assert_eq!(d.reason, Reason::NotAdmitted);
    let lines = audit_lines("t-other");
    assert!(
        lines[0].contains("principal=user:alice workload=job-1 entry=t-other dest=db.t.test:5432 decision=denied reason=not_admitted"),
        "{lines:?}"
    );
}

#[tokio::test]
async fn tunnel_denied_address_403_audit_dest_is_the_address() {
    let r = rig("t-den", "db.t.test", &[("db.t.test", &["10.96.0.9"])]);
    let t = tunnel_token(&r, &["t-den"]);
    let d = deny(run(&r, meta("db.t.test:5432", Some(&t))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::DenyList);
    let lines = audit_lines("t-den");
    assert!(
        lines[0].ends_with("dest=10.96.0.9:5432 decision=denied reason=deny_list"),
        "{lines:?}"
    );
    assert_eq!(r.state.tunnel_concurrency.tracked_keys(), 0);
}

#[tokio::test]
async fn tunnel_mixed_answer_fails_whole_attempt() {
    let r = rig(
        "t-mix",
        "db.t.test",
        &[("db.t.test", &["93.184.216.34", "10.96.0.9"])],
    );
    let t = tunnel_token(&r, &["t-mix"]);
    let d = deny(run(&r, meta("db.t.test:5432", Some(&t))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::DenyList);
    assert!(audit_lines("t-mix")[0].contains("dest=10.96.0.9:5432 "));
}

#[tokio::test]
async fn tunnel_ipv6_only_403_not_ipv4() {
    let r = rig("t-v6", "db.t.test", &[("db.t.test", &["2001:db8::1"])]);
    let t = tunnel_token(&r, &["t-v6"]);
    let d = deny(run(&r, meta("db.t.test:5432", Some(&t))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::NotIpv4);
    assert!(
        audit_lines("t-v6")[0].ends_with("dest=[2001:db8::1]:5432 decision=denied reason=not_ipv4")
    );
}

#[tokio::test]
async fn tunnel_dns_failure_403_dns_failed_names_the_authority() {
    let r = rig("t-dns", "db.t.test", &[]);
    let t = tunnel_token(&r, &["t-dns"]);
    let d = deny(run(&r, meta("db.t.test:5432", Some(&t))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.body, DenyBody::Empty);
    assert_eq!(d.reason, Reason::DnsFailed);
    assert!(
        audit_lines("t-dns")[0].ends_with("dest=db.t.test:5432 decision=denied reason=dns_failed")
    );
}

#[tokio::test]
async fn tunnel_cap_reached_503_after_8() {
    let r = rig("t-cap", "db.t.test", GOOD);
    let t = tunnel_token(&r, &["t-cap"]);
    let mut held = Vec::new();
    for _ in 0..MAX_TUNNELS_PER_ENTRY {
        held.push(allow(run(&r, meta("db.t.test:5432", Some(&t))).await));
    }
    let d = deny(run(&r, meta("db.t.test:5432", Some(&t))).await);
    assert_eq!(d.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(d.body, DenyBody::Empty);
    assert_eq!(d.reason, Reason::CapReached);
    assert!(audit_lines("t-cap")[0]
        .ends_with("dest=93.184.216.34:5432 decision=denied reason=cap_reached"));
}

#[tokio::test]
async fn tunnel_permit_released_when_verdict_dropped() {
    let r = rig("t-rel", "db.t.test", GOOD);
    let t = tunnel_token(&r, &["t-rel"]);
    let mut held = Vec::new();
    for _ in 0..MAX_TUNNELS_PER_ENTRY {
        held.push(allow(run(&r, meta("db.t.test:5432", Some(&t))).await));
    }
    assert!(matches!(
        run(&r, meta("db.t.test:5432", Some(&t))).await,
        Verdict::Deny(_)
    ));
    drop(held.pop());
    held.push(allow(run(&r, meta("db.t.test:5432", Some(&t))).await));
    drop(held);
    assert_eq!(r.state.tunnel_concurrency.tracked_keys(), 0);
}

#[tokio::test]
async fn non_tunnel_authority_goes_to_the_public_path_and_asks_for_credentials() {
    let r = rig("t-no", "db.t.test", GOOD);
    let d = deny(run(&r, meta("elsewhere.test:5432", None)).await);
    assert_eq!(d.status, StatusCode::PROXY_AUTHENTICATION_REQUIRED);
}

#[tokio::test]
async fn tunnel_cluster_is_tcp_and_deny_labels_name_the_tunnel_entry() {
    let r = rig("t-cl", "db.t.test", GOOD);
    let ctx = DecisionCtx::new(&r.state);
    let t = tunnel_token(&r, &["t-cl"]);
    let m = meta("db.t.test:5432", Some(&t));
    let v = super::super::decide(&ctx, m.clone()).await;
    assert_eq!(super::super::metrics_entry(&ctx, &m, &v), "t-cl");
    assert_eq!(
        super::super::Cluster::of(&allow(v)),
        super::super::Cluster::Tcp
    );
    // A refusal before any token: still labelled with the tunnel entry the authority names.
    let m = meta("db.t.test:5432", None);
    let v = super::super::decide(&ctx, m.clone()).await;
    assert!(matches!(v, Verdict::Deny(_)));
    assert_eq!(super::super::metrics_entry(&ctx, &m, &v), "t-cl");
    // An authority naming no entry has no label.
    let m = meta("elsewhere.test:5432", None);
    let v = super::super::decide(&ctx, m.clone()).await;
    assert_eq!(super::super::metrics_entry(&ctx, &m, &v), "none");
}

#[tokio::test]
async fn scoped_token_refused_by_the_tunnel_route() {
    let r = rig("t-sc", "db.t.test", GOOD);
    let scope = crate::TargetScope::parse(
        &serde_json::json!({"targets": [{"host": "db.t.test", "ports": [5432]}]}),
    )
    .unwrap();
    // A scoped token that names the tunnel entry is still no tunnel token: `verify_tunnel` refuses its type.
    let scoped = r
        .ring
        .mint_job_with_services(
            uuid::Uuid::from_u128(1),
            "user:alice",
            &creds(&["t-sc"]),
            "",
            &[],
            Duration::from_secs(60),
            &crate::ScopeClaim::Scoped {
                root: "3f2b6d1e-8a54-4c1f-9d57-0a1b2c3d4e5f".parse().unwrap(),
                scope: Arc::new(scope),
            },
        )
        .unwrap();
    let d = deny(run(&r, meta("db.t.test:5432", Some(&scoped))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.body, DenyBody::Empty);
    assert_eq!(d.reason, Reason::InvalidToken);
    assert_eq!(r.state.tunnel_concurrency.tracked_keys(), 0);
}
