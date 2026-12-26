//! Unit tests of the public decision. Each asserts the `Verdict` and the audit line it emitted.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};

use super::super::{
    testkit, Allow, DecisionCtx, Deny, DenyBody, Mode, RequestMeta, Route, Scheme, TimeoutClass,
    Verdict,
};
use crate::catalog::{Catalog, CredentialId};
use crate::connect::Resolver;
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

/// A public entry never reads a secret; any read is a bug.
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

fn public_entry(
    id: &str,
    hosts: &[&str],
    ports: &[u16],
    allow_private: &[&str],
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "public": {"hosts": hosts, "ports": ports, "allow_private_cidrs": allow_private},
    })
}

struct Rig {
    state: Arc<crate::proxy::AppState>,
    ring: KeyRing,
}

fn rig(entries: Vec<serde_json::Value>, resolver: Arc<MapResolver>) -> Rig {
    let _ = crate::proxy::LOG_LINES.get_or_init(Default::default);
    let catalog = Catalog::from_json(&serde_json::json!({ "entries": entries })).unwrap();
    let ring = KeyRing::generate("k1");
    let state = testkit::state_with_ranges(
        catalog.entries,
        &["10.96.0.0/12".parse().unwrap()],
        ring.clone(),
        resolver,
        Arc::new(NoStore),
    );
    Rig { state, ring }
}

fn token_for(rig: &Rig, creds: &[&str]) -> String {
    let creds: Vec<CredentialId> = creds
        .iter()
        .map(|c| CredentialId((*c).to_string()))
        .collect();
    rig.ring
        .mint(
            "job-1",
            "user:alice",
            &creds,
            Duration::from_secs(60),
            &crate::ScopeClaim::Unscoped,
        )
        .unwrap()
}

fn meta(target: &str, token: Option<&str>) -> RequestMeta {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, HeaderValue::from_static("broker.test"));
    headers.insert("x-client", HeaderValue::from_static("keep"));
    headers.insert(
        header::PROXY_AUTHORIZATION,
        HeaderValue::from_static("Basic abc"),
    );
    headers.insert(header::COOKIE, HeaderValue::from_static("a=b"));
    if let Some(t) = token {
        headers.insert(
            HeaderName::from_static("x-kubeclaw-token"),
            HeaderValue::from_str(t).unwrap(),
        );
    }
    RequestMeta {
        mode: Mode::Path,
        method: Method::GET,
        target: target.to_string(),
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

fn text_of(d: &Deny) -> &'static str {
    match &d.body {
        DenyBody::Text(t) => t,
        other => panic!("not a text body: {other:?}"),
    }
}

fn sock(list: &[&str], port: u16) -> Vec<SocketAddr> {
    list.iter()
        .map(|ip| SocketAddr::new(ip.parse().unwrap(), port))
        .collect()
}

fn audit_lines(entry: &str) -> Vec<String> {
    let needle = format!("entry={entry} ");
    crate::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains("audit ") && l.contains(&needle))
        .cloned()
        .collect()
}

fn one_entry(id: &str, resolver: Arc<MapResolver>) -> Rig {
    rig(
        vec![public_entry(
            id,
            &["*.pub.test", "api.pub.test"],
            &[443],
            &[],
        )],
        resolver,
    )
}

#[tokio::test]
async fn public_allow_lists_survivors_https_only_no_credential() {
    let r = one_entry(
        "p-allow",
        MapResolver::with(&[("api.pub.test", &["93.184.216.34", "93.184.216.35"])]),
    );
    let token = token_for(&r, &["p-allow"]);
    let a = allow(run(&r, meta("/p-allow/api.pub.test/v1/x?a=1", Some(&token))).await);
    assert_eq!(a.route, Route::Public);
    assert_eq!(a.dial, sock(&["93.184.216.34", "93.184.216.35"], 443));
    assert_eq!(a.scheme, Scheme::Tls);
    assert_eq!(a.timeout, TimeoutClass::Public);
    assert_eq!(a.authority, "api.pub.test:443");
    assert_eq!(a.path_and_query, "/v1/x?a=1");
    assert!(a.set_headers.is_empty() && a.body.is_none() && !a.needs_body);
    assert_eq!(a.audit.dest, "api.pub.test");
    assert_eq!(a.audit.kind, "public:443");
    assert!(a.remove_headers.contains(&header::PROXY_AUTHORIZATION));
    assert!(a.remove_headers.contains(&header::HOST));
    let sent = a.apply_headers(&meta("/x", Some(&token)).headers);
    assert!(sent.contains_key("x-client") && sent.contains_key(header::COOKIE));
    for gone in ["host", "x-kubeclaw-token", "proxy-authorization"] {
        assert!(
            !sent.contains_key(gone),
            "{gone} must not reach a public host"
        );
    }
}

#[tokio::test]
async fn public_forwarded_and_referer_headers_pass_through() {
    let r = one_entry(
        "p-fwd",
        MapResolver::with(&[("api.pub.test", &["93.184.216.34"])]),
    );
    let token = token_for(&r, &["p-fwd"]);
    let mut m = meta("/p-fwd/api.pub.test/x", Some(&token));
    m.headers
        .insert("forwarded", HeaderValue::from_static("for=1.2.3.4"));
    m.headers.insert(
        header::REFERER,
        HeaderValue::from_static("https://caller.test/"),
    );
    let a = allow(run(&r, m.clone()).await);
    for kept in ["forwarded", "referer"] {
        assert!(
            !a.remove_headers.iter().any(|n| n == kept),
            "{kept} must not be removed: {:?}",
            a.remove_headers
        );
    }
    let sent = a.apply_headers(&m.headers);
    assert_eq!(sent.get("forwarded").unwrap(), "for=1.2.3.4");
    assert_eq!(sent.get(header::REFERER).unwrap(), "https://caller.test/");
}

#[tokio::test]
async fn public_unadmitted_host_403_not_admitted_audit_dash() {
    let r = one_entry(
        "p-notadm",
        MapResolver::with(&[("evil.test", &["93.184.216.34"])]),
    );
    let token = token_for(&r, &["p-notadm"]);
    // A malformed destination names nothing: host=- port=-.
    let d = deny(run(&r, meta("/p-notadm/1.2.3.4/x", Some(&token))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(text_of(&d), "destination not allowed");
    assert_eq!(d.reason, Reason::NotAdmitted);
    // A well-formed name the policy refuses is named with its port.
    let d = deny(run(&r, meta("/p-notadm/evil.test/x", Some(&token))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::NotAdmitted);
    let lines = audit_lines("p-notadm");
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].contains("kind=public host=- port=- decision=denied status=- reason=not_admitted"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].contains(
            "kind=public host=evil.test port=443 decision=denied status=- reason=not_admitted"
        ),
        "{}",
        lines[1]
    );
}

#[tokio::test]
async fn public_bad_port_403() {
    let r = one_entry(
        "p-port",
        MapResolver::with(&[("api.pub.test", &["93.184.216.34"])]),
    );
    let token = token_for(&r, &["p-port"]);
    let d = deny(run(&r, meta("/p-port/api.pub.test:8443/x", Some(&token))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(text_of(&d), "destination not allowed");
    let lines = audit_lines("p-port");
    assert!(
        lines[0].contains("host=api.pub.test port=8443 decision=denied"),
        "{lines:?}"
    );
}

#[tokio::test]
async fn public_all_denied_403_deny_list() {
    // The counter that must stay unmoved is process-global: tests/decision_public_dns_counter.rs pins it alone.
    let r = one_entry(
        "p-denied",
        MapResolver::with(&[("api.pub.test", &["127.0.0.1", "10.96.0.9", "192.168.1.1"])]),
    );
    let token = token_for(&r, &["p-denied"]);
    let d = deny(run(&r, meta("/p-denied/api.pub.test/x", Some(&token))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(text_of(&d), "destination not allowed");
    assert_eq!(d.reason, Reason::DenyList);
    let lines = audit_lines("p-denied");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("host=api.pub.test port=443 decision=denied status=- reason=deny_list"),
        "{}",
        lines[0]
    );
}

#[tokio::test]
async fn public_all_ipv6_reason_not_ipv4() {
    let r = one_entry(
        "p-v6",
        MapResolver::with(&[("api.pub.test", &["2001:db8::1"])]),
    );
    let token = token_for(&r, &["p-v6"]);
    let d = deny(run(&r, meta("/p-v6/api.pub.test/x", Some(&token))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::NotIpv4);
    assert!(audit_lines("p-v6")[0].contains("decision=denied status=- reason=not_ipv4"));
}

#[tokio::test]
async fn public_dns_failure_502_error_dns_failed() {
    let r = one_entry("p-nodns", MapResolver::with(&[]));
    let token = token_for(&r, &["p-nodns"]);
    let d = deny(run(&r, meta("/p-nodns/api.pub.test/x", Some(&token))).await);
    assert_eq!(d.status, StatusCode::BAD_GATEWAY);
    assert_eq!(text_of(&d), "upstream request failed");
    assert_eq!(d.reason, Reason::DnsFailed);
    let lines = audit_lines("p-nodns");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("host=api.pub.test port=443 decision=error status=- reason=dns_failed"),
        "{}",
        lines[0]
    );
}

#[tokio::test]
async fn public_missing_client_is_500_upstream_error_never_static_fallback() {
    let mut r = one_entry(
        "p-noclient",
        MapResolver::with(&[("api.pub.test", &["93.184.216.34"])]),
    );
    let token = token_for(&r, &["p-noclient"]);
    // The same catalog served by a state whose public egress was not built.
    let state = Arc::get_mut(&mut r.state).unwrap();
    state.public = None;
    let d = deny(run(&r, meta("/p-noclient/api.pub.test/x", Some(&token))).await);
    assert_eq!(d.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text_of(&d), "upstream request failed");
    assert_eq!(d.reason, Reason::UpstreamError);
    let lines = audit_lines("p-noclient");
    assert!(
        lines[0]
            .contains("host=api.pub.test port=443 decision=error status=- reason=upstream_error"),
        "{lines:?}"
    );
}

#[tokio::test]
async fn public_token_refusals_use_public_audit_variant() {
    let r = one_entry(
        "p-tok",
        MapResolver::with(&[("api.pub.test", &["93.184.216.34"])]),
    );
    let d = deny(run(&r, meta("/p-tok/api.pub.test/x", None)).await);
    assert_eq!(d.status, StatusCode::UNAUTHORIZED);
    assert_eq!(text_of(&d), "missing capability token");
    let d = deny(run(&r, meta("/p-tok/api.pub.test/x", Some("not.a.token"))).await);
    assert_eq!(text_of(&d), "invalid token");
    let other = token_for(&r, &["some-other"]);
    let d = deny(run(&r, meta("/p-tok/api.pub.test/x", Some(&other))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(text_of(&d), "credential not authorized");
    let lines = audit_lines("p-tok");
    assert_eq!(lines.len(), 3, "{lines:?}");
    for (line, reason) in lines
        .iter()
        .zip(["no_credential", "invalid_token", "not_admitted"])
    {
        assert!(
            line.contains(&format!(
                "kind=public host=- port=- decision=denied status=- reason={reason}"
            )),
            "{line}"
        );
    }
    assert!(lines[2].contains("principal=user:alice"), "{}", lines[2]);
}

#[tokio::test]
async fn public_private_space_needs_allow_private_cidrs() {
    let resolver = MapResolver::with(&[("api.pub.test", &["192.168.9.9"])]);
    let r = rig(
        vec![
            public_entry("p-open", &["api.pub.test"], &[443], &["192.168.9.9/32"]),
            public_entry("p-shut", &["api.pub.test"], &[443], &[]),
        ],
        resolver,
    );
    let token = token_for(&r, &["p-open", "p-shut"]);
    let a = allow(run(&r, meta("/p-open/api.pub.test/x", Some(&token))).await);
    assert_eq!(a.dial, sock(&["192.168.9.9"], 443));
    let d = deny(run(&r, meta("/p-shut/api.pub.test/x", Some(&token))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::DenyList);
}

#[tokio::test]
async fn public_mixed_answer_keeps_survivor_order() {
    let r = one_entry(
        "p-mixed",
        MapResolver::with(&[(
            "api.pub.test",
            &["93.184.216.40", "127.0.0.1", "2001:db8::1", "93.184.216.34"],
        )]),
    );
    let token = token_for(&r, &["p-mixed"]);
    let a = allow(run(&r, meta("/p-mixed/api.pub.test/x", Some(&token))).await);
    assert_eq!(a.dial, sock(&["93.184.216.40", "93.184.216.34"], 443));
}

#[tokio::test]
async fn public_traversal_is_400_before_token() {
    let r = one_entry("p-dots", MapResolver::with(&[]));
    let d = deny(run(&r, meta("/p-dots/api.pub.test/a/%2e%2e/b", None)).await);
    assert_eq!(d.status, StatusCode::BAD_REQUEST);
    assert_eq!(text_of(&d), "path traversal is not allowed");
    assert!(audit_lines("p-dots").is_empty());
}

/// Two public entries for the SAME host with different `allow_private_cidrs`: the entry that opens the private address
/// is allowed it, the other is refused it, and the address pinned for one is never dialled through the other's client.
#[tokio::test]
async fn two_entries_same_host_never_dial_each_others_addresses() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    let r = rig(
        vec![
            public_entry("p-open", &["x.pub.test"], &[443], &["192.168.9.9/32"]),
            public_entry("p-shut", &["x.pub.test"], &[443], &[]),
        ],
        MapResolver::with(&[("x.pub.test", &["192.168.9.9"])]),
    );
    let token = token_for(&r, &["p-open", "p-shut"]);
    // Interleaved and concurrent decisions: the verdict of one never leaks into the other.
    for _ in 0..8 {
        let (open, shut) = tokio::join!(
            run(&r, meta("/p-open/x.pub.test/a", Some(&token))),
            run(&r, meta("/p-shut/x.pub.test/a", Some(&token))),
        );
        assert_eq!(allow(open).dial, sock(&["192.168.9.9"], 443));
        assert_eq!(deny(shut).reason, Reason::DenyList);
    }
    // The wire: while the open entry has the host pinned (here to the local listener), the shut entry's client still
    // cannot resolve it, so nothing reaches the listener through it.
    let public = r.state.public.as_ref().unwrap();
    let _pin = public.pins("p-open").unwrap().pin("x.pub.test", &[local]);
    let shut_client = public.client("p-shut").unwrap();
    let err = shut_client
        .get("https://x.pub.test:443/")
        .send()
        .await
        .expect_err("the shut entry has nothing pinned");
    assert!(err.is_connect(), "{err}");
    let nothing = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
    assert!(
        nothing.is_err(),
        "the shut client reached the open entry's address"
    );
    // Control: the open entry's own client does dial the pinned address.
    let open_client = public.client("p-open").unwrap().clone();
    let send = tokio::spawn(async move { open_client.get("https://x.pub.test:443/").send().await });
    let accepted = tokio::time::timeout(Duration::from_secs(10), listener.accept()).await;
    assert!(accepted.is_ok(), "the open client never dialled its pin");
    send.abort();
}

#[tokio::test]
async fn public_cluster_is_tls_public_and_host_header_drops_443() {
    let r = one_entry(
        "p-cl",
        MapResolver::with(&[("api.pub.test", &["93.184.216.34"])]),
    );
    let token = token_for(&r, &["p-cl"]);
    let a = allow(run(&r, meta("/p-cl/api.pub.test/v1/x", Some(&token))).await);
    assert_eq!(
        super::super::Cluster::of(&a),
        super::super::Cluster::TlsPublic
    );
    assert_eq!(a.host_header(), "api.pub.test");
}

#[tokio::test]
async fn public_path_equals_what_the_url_parser_sends() {
    let r = one_entry(
        "p-dot",
        MapResolver::with(&[("api.pub.test", &["93.184.216.34"])]),
    );
    let token = token_for(&r, &["p-dot"]);
    for (rest, want) in [
        ("/a/./b", "/a/b"),
        ("/a/%2e/b", "/a/b"),
        ("/a/%2E/b?x=1", "/a/b?x=1"),
        ("/a/b/.", "/a/b/"),
        ("/a/./b?k=./", "/a/b?k=./"),
    ] {
        let a = allow(
            run(
                &r,
                meta(&format!("/p-dot/api.pub.test{rest}"), Some(&token)),
            )
            .await,
        );
        assert_eq!(a.path_and_query, want, "{rest}");
        // The same bytes reqwest's URL parsing (what the handler sends through) yields.
        let url = reqwest::Url::parse(&format!("https://api.pub.test:443{rest}")).unwrap();
        let mut sent = url.path().to_string();
        if let Some(q) = url.query() {
            sent.push('?');
            sent.push_str(q);
        }
        assert_eq!(a.path_and_query, sent, "{rest}");
    }
}

// ---- the task target scope and catalog request rules ---------------------------------------------------------------

const ROOT: &str = "3f2b6d1e-8a54-4c1f-9d57-0a1b2c3d4e5f";

async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    let guard = super::super::REFUSAL_SERIAL.lock().await;
    let _ = crate::proxy::LOG_LINES.get_or_init(Default::default);
    if crate::egress_report::installed().is_none() {
        crate::egress_report::install(crate::egress_report::Reporter::new(1024, 256));
    }
    guard
}

fn scoped_token(rig: &Rig, creds: &[&str], targets: serde_json::Value) -> String {
    let creds: Vec<CredentialId> = creds
        .iter()
        .map(|c| CredentialId((*c).to_string()))
        .collect();
    let scope = crate::TargetScope::parse(&serde_json::json!({ "targets": targets })).unwrap();
    rig.ring
        .mint_job_with_services(
            uuid::Uuid::from_u128(1),
            "user:alice",
            &creds,
            "",
            &[],
            Duration::from_secs(60),
            &crate::ScopeClaim::Scoped {
                root: ROOT.parse().unwrap(),
                scope: Arc::new(scope),
            },
        )
        .unwrap()
}

#[tokio::test]
async fn public_path_host_is_canonicalised_and_gated() {
    let _s = serial().await;
    let r = one_entry(
        "p-sc",
        MapResolver::with(&[("api.pub.test", &["93.184.216.34"])]),
    );
    // In scope: the name target names the host and the default port 443.
    let t = scoped_token(&r, &["p-sc"], serde_json::json!([{"host": "api.pub.test"}]));
    let a = allow(run(&r, meta("/p-sc/api.pub.test/v1/x?a=1", Some(&t))).await);
    assert_eq!(a.dial, sock(&["93.184.216.34"], 443));
    assert_eq!(a.actor.as_ref().unwrap().scope_root, ROOT);
    // Another host of the entry's own allow-list is out of this task's scope; nothing resolved for it.
    let other = scoped_token(
        &r,
        &["p-sc"],
        serde_json::json!([{"host": "elsewhere.test"}]),
    );
    let d = deny(
        run(
            &r,
            meta("/p-sc/api.pub.test/api/secret-token-123?q=x", Some(&other)),
        )
        .await,
    );
    assert_eq!(d.reason, Reason::OutOfScope);
    assert_eq!(text_of(&d), "destination outside the task target scope");
    let lines = audit_lines("p-sc");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0]
        .contains("host=api.pub.test port=443 decision=denied status=- reason=out_of_scope"));
    assert!(lines[0].ends_with(&format!("scope_root={ROOT}")));
    assert!(!lines[0].contains("secret-token-123") && !lines[0].contains("q=x"));
    // A scope port other than 443 refuses the default.
    let port8 = scoped_token(
        &r,
        &["p-sc"],
        serde_json::json!([{"host": "api.pub.test", "ports": [8443]}]),
    );
    let d = deny(run(&r, meta("/p-sc/api.pub.test/x", Some(&port8))).await);
    assert_eq!(d.reason, Reason::OutOfScope);
}

#[tokio::test]
async fn public_scope_and_catalog_rules_gate_the_serialised_path() {
    let _s = serial().await;
    let mut e = public_entry("p-rules", &["api.pub.test"], &[443], &[]);
    e["requests"] = serde_json::json!({"deny": [{"methods": ["*"], "path": "/admin/**"}]});
    let r = rig(
        vec![e],
        MapResolver::with(&[("api.pub.test", &["93.184.216.34"])]),
    );
    let t = scoped_token(
        &r,
        &["p-rules"],
        serde_json::json!([{"host": "api.pub.test",
            "requests": {"allow": [{"methods": ["GET"], "path": "/v1/**"}]}}]),
    );
    allow(run(&r, meta("/p-rules/api.pub.test/v1/./x", Some(&t))).await);
    let d = deny(run(&r, meta("/p-rules/api.pub.test/v1/../admin/x", Some(&t))).await);
    // The traversal check answers first, as it always did.
    assert_eq!(d.status, StatusCode::BAD_REQUEST);
    // The scope reads first: its allow list misses /admin.
    let d = deny(run(&r, meta("/p-rules/api.pub.test/admin/x", Some(&t))).await);
    assert_eq!(text_of(&d), "request not allowed by the task target scope");
    // Without scope rules the entry's own deny answers.
    let open = scoped_token(
        &r,
        &["p-rules"],
        serde_json::json!([{"host": "api.pub.test"}]),
    );
    let d = deny(run(&r, meta("/p-rules/api.pub.test/admin/x", Some(&open))).await);
    assert_eq!(text_of(&d), "request not allowed by entry policy");
    let d = deny(run(&r, meta("/p-rules/api.pub.test/other", Some(&t))).await);
    assert_eq!(text_of(&d), "request not allowed by the task target scope");
    let d = deny(run(&r, meta("/p-rules/api.pub.test/v1/a%2fb", Some(&t))).await);
    assert_eq!(d.reason, Reason::PathNotAllowed);
    let mut m = meta("/p-rules/api.pub.test/v1/x", Some(&t));
    m.headers
        .insert("x-http-method-override", HeaderValue::from_static("DELETE"));
    let a = allow(run(&r, m).await);
    assert!(a
        .remove_headers
        .iter()
        .any(|n| n == "x-http-method-override"));
}

#[tokio::test]
async fn a_scoped_public_request_gets_its_own_client_and_pin_board() {
    let r = one_entry(
        "p-oneshot",
        MapResolver::with(&[("api.pub.test", &["93.184.216.34"])]),
    );
    let public = r.state.public.as_ref().unwrap();
    let (_, one_a) = public.one_shot("p-oneshot").expect("a one-shot client");
    let (_, one_b) = public.one_shot("p-oneshot").expect("a one-shot client");
    let shared = public.pins("p-oneshot").unwrap();
    assert!(!Arc::ptr_eq(&one_a, shared));
    assert!(!Arc::ptr_eq(&one_a, &one_b));
    assert!(public.one_shot("no-such-entry").is_none());
}
