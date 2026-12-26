//! Unit tests of the static decision. Each asserts the `Verdict` (and the secret store's read counter where named).

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use zeroize::Zeroizing;

use super::super::{
    testkit, Cluster, DecisionCtx, Deny, DenyBody, Mode, RequestMeta, Route, Scheme, Verdict,
};
use crate::catalog::{Catalog, CredentialId};
use crate::connect::Resolver;
use crate::egress_report::Reason;
use crate::secrets::{SecretError, SecretLocator, SecretStore, StoredSecret};
use crate::token::KeyRing;

const SECRET: &str = "sk-live-s3cr3t";

#[derive(Default)]
struct MapResolver {
    map: Mutex<HashMap<String, Vec<IpAddr>>>,
    lookups: AtomicUsize,
}

impl MapResolver {
    fn with(host: &str, ips: &[&str]) -> Arc<MapResolver> {
        let r = MapResolver::default();
        r.map.lock().unwrap().insert(
            host.to_string(),
            ips.iter().map(|ip| ip.parse().unwrap()).collect(),
        );
        Arc::new(r)
    }
}

#[async_trait::async_trait]
impl Resolver for MapResolver {
    async fn lookup(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        self.map
            .lock()
            .unwrap()
            .get(host)
            .map(|ips| ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown host"))
    }
}

struct CountingStore {
    reads: AtomicUsize,
    down: bool,
}

impl CountingStore {
    fn new(down: bool) -> Arc<CountingStore> {
        Arc::new(CountingStore {
            reads: AtomicUsize::new(0),
            down,
        })
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl SecretStore for CountingStore {
    async fn get(&self, _r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self.down {
            return Err(SecretError::Unavailable("backend down".into()));
        }
        Ok(StoredSecret {
            value: Zeroizing::new(SECRET.to_string()),
            binding: None,
        })
    }

    async fn put(&self, _r: &SecretLocator, _v: &StoredSecret) -> Result<u64, SecretError> {
        Err(SecretError::Denied)
    }

    async fn delete(&self, _r: &SecretLocator) -> Result<(), SecretError> {
        Err(SecretError::Denied)
    }
}

fn host_entry(
    id: &str,
    host: &str,
    port: u16,
    position: serde_json::Value,
    cred: bool,
) -> serde_json::Value {
    let mut e = serde_json::json!({
        "id": id, "host": host, "port": port, "position": position, "base_url_envs": {}
    });
    if cred {
        e["credential_ref"] = serde_json::json!({"kind": "Secret", "name": "s", "key": "k"});
    }
    e
}

fn range_entry(id: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id, "cidr": "203.0.113.0/24", "ports": [8080], "position": "header", "base_url_envs": {}
    })
}

struct Rig {
    state: Arc<crate::proxy::AppState>,
    ring: KeyRing,
    store: Arc<CountingStore>,
    resolver: Arc<MapResolver>,
}

fn rig(entries: Vec<serde_json::Value>, resolver: Arc<MapResolver>, store_down: bool) -> Rig {
    let _ = crate::proxy::LOG_LINES.get_or_init(Default::default);
    let catalog = Catalog::from_json(&serde_json::json!({ "entries": entries })).unwrap();
    let ring = KeyRing::generate("k1");
    let store = CountingStore::new(store_down);
    let state = testkit::state_with_ranges(
        catalog.entries,
        &["10.96.0.0/12".parse().unwrap()],
        ring.clone(),
        resolver.clone(),
        store.clone(),
    );
    Rig {
        state,
        ring,
        store,
        resolver,
    }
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

fn meta(target: &str, token: Option<&str>, body: Option<&'static [u8]>) -> RequestMeta {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, HeaderValue::from_static("broker.test"));
    headers.insert("x-client", HeaderValue::from_static("keep"));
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
        body: body.map(Bytes::from_static),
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

fn allow(v: Verdict) -> Box<super::super::Allow> {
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

fn dns_denied_total() -> u64 {
    crate::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix("kubeclaw_broker_dns_denied_total "))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

#[tokio::test]
async fn static_allow_stamps_bearer_and_lists_every_survivor() {
    let r = rig(
        vec![host_entry(
            "s-bearer",
            "api.test",
            443,
            "header".into(),
            true,
        )],
        MapResolver::with("api.test", &["93.184.216.34", "93.184.216.35"]),
        false,
    );
    let token = token_for(&r, &["s-bearer"]);
    let a = allow(run(&r, meta("/s-bearer/v1/x", Some(&token), Some(b""))).await);
    assert_eq!(a.route, Route::Static);
    assert_eq!(a.dial, sock(&["93.184.216.34", "93.184.216.35"], 443));
    assert_eq!(a.scheme, Scheme::Tls);
    assert_eq!(a.authority, "api.test:443");
    assert_eq!(a.path_and_query, "/v1/x");
    assert_eq!(a.audit.dest, "api.test:443");
    assert_eq!(a.set_headers.len(), 1);
    let (name, value) = &a.set_headers[0];
    assert_eq!(name, header::AUTHORIZATION);
    assert_eq!(value.to_str().unwrap(), format!("Bearer {SECRET}"));
    assert!(value.is_sensitive());
    let removed: Vec<&str> = a.remove_headers.iter().map(|n| n.as_str()).collect();
    assert!(
        removed.contains(&"host") && removed.contains(&"x-kubeclaw-token"),
        "{removed:?}"
    );
    assert_eq!(r.store.reads(), 1);
}

#[tokio::test]
async fn static_named_header_and_query_positions() {
    let r = rig(
        vec![
            host_entry(
                "s-named",
                "api.test",
                443,
                serde_json::json!({"type": "header", "name": "x-api-key"}),
                true,
            ),
            host_entry(
                "s-query",
                "api.test",
                443,
                serde_json::json!({"type": "query", "param": "key"}),
                true,
            ),
        ],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let token = token_for(&r, &["s-named", "s-query"]);
    let named = allow(run(&r, meta("/s-named/p", Some(&token), Some(b""))).await);
    assert_eq!(named.set_headers.len(), 1);
    assert_eq!(named.set_headers[0].0.as_str(), "x-api-key");
    assert_eq!(named.set_headers[0].1.to_str().unwrap(), SECRET);
    let query = allow(run(&r, meta("/s-query/p?a=1&key=evil", Some(&token), Some(b""))).await);
    assert!(query.set_headers.is_empty());
    assert!(
        query.path_and_query.starts_with("/p?"),
        "{}",
        query.path_and_query
    );
    assert!(query.path_and_query.contains("a=1"));
    assert!(query.path_and_query.contains(&format!("key={SECRET}")));
    assert!(!query.path_and_query.contains("evil"));
}

#[tokio::test]
async fn static_body_position_rewrites_body_and_sets_needs_body() {
    let r = rig(
        vec![host_entry(
            "s-body",
            "api.test",
            443,
            serde_json::json!({"type": "body", "field": "client_secret"}),
            true,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let token = token_for(&r, &["s-body"]);
    let mut m = meta(
        "/s-body/oauth",
        Some(&token),
        Some(b"a=1&client_secret=evil"),
    );
    m.headers
        .insert(header::CONTENT_LENGTH, HeaderValue::from_static("22"));
    let a = allow(run(&r, m).await);
    assert!(!a.needs_body);
    let body = String::from_utf8(a.body.clone().unwrap().to_vec()).unwrap();
    assert!(
        body.contains("a=1") && body.contains(&format!("client_secret={SECRET}")),
        "{body}"
    );
    assert!(!body.contains("evil"));
    assert!(a.remove_headers.contains(&header::CONTENT_LENGTH));
}

#[tokio::test]
async fn static_body_position_without_body_reads_no_secret() {
    let r = rig(
        vec![host_entry(
            "s-nobody",
            "api.test",
            443,
            serde_json::json!({"type": "body", "field": "client_secret"}),
            true,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let token = token_for(&r, &["s-nobody"]);
    let a = allow(run(&r, meta("/s-nobody/oauth", Some(&token), None)).await);
    assert!(a.needs_body);
    assert!(a.dial.is_empty());
    assert_eq!(r.store.reads(), 0);
    assert_eq!(r.resolver.lookups.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn static_missing_token_is_401_text() {
    let r = rig(
        vec![host_entry(
            "s-notoken",
            "api.test",
            443,
            "header".into(),
            true,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let d = deny(run(&r, meta("/s-notoken/x", None, Some(b""))).await);
    assert_eq!(d.status, StatusCode::UNAUTHORIZED);
    assert_eq!(text_of(&d), "missing capability token");
    assert_eq!(d.reason, Reason::NoCredential);
    assert_eq!(r.store.reads(), 0);
    let lines = audit_lines("s-notoken");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("dest=api.test:443 decision=denied reason=no_credential"),
        "{}",
        lines[0]
    );
}

#[tokio::test]
async fn static_invalid_token_is_401_invalid_token() {
    let r = rig(
        vec![host_entry(
            "s-badtoken",
            "api.test",
            443,
            "header".into(),
            true,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let d = deny(run(&r, meta("/s-badtoken/x", Some("not.a.token"), Some(b""))).await);
    assert_eq!(d.status, StatusCode::UNAUTHORIZED);
    assert_eq!(text_of(&d), "invalid token");
    assert_eq!(d.reason, Reason::InvalidToken);
}

#[tokio::test]
async fn static_wrong_entry_is_403_credential_not_authorized() {
    let r = rig(
        vec![host_entry(
            "s-wrong",
            "api.test",
            443,
            "header".into(),
            true,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let token = token_for(&r, &["some-other-entry"]);
    let d = deny(run(&r, meta("/s-wrong/x", Some(&token), Some(b""))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(text_of(&d), "credential not authorized");
    assert_eq!(d.reason, Reason::NotAdmitted);
    assert_eq!(r.store.reads(), 0);
}

#[tokio::test]
async fn static_passthrough_host_needs_no_token() {
    let r = rig(
        vec![host_entry("s-pass", "web.test", 80, "header".into(), false)],
        MapResolver::with("web.test", &["93.184.216.34"]),
        false,
    );
    let a = allow(run(&r, meta("/s-pass/page", None, Some(b""))).await);
    assert!(a.set_headers.is_empty());
    assert!(a.actor.is_none());
    assert_eq!(a.dial, sock(&["93.184.216.34"], 80));
    assert_eq!(r.store.reads(), 0);
}

#[tokio::test]
async fn static_unknown_path_is_404() {
    let r = rig(
        vec![],
        MapResolver::with("x.test", &["93.184.216.34"]),
        false,
    );
    let d = deny(run(&r, meta("/nothing/x", None, None)).await);
    assert_eq!(d.status, StatusCode::NOT_FOUND);
    assert_eq!(text_of(&d), "no catalog entry for this path");
}

#[tokio::test]
async fn static_dotdot_is_400_before_token() {
    let r = rig(
        vec![host_entry("s-dots", "api.test", 443, "header".into(), true)],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let d = deny(run(&r, meta("/s-dots/a/%2e%2e/b", None, Some(b""))).await);
    assert_eq!(d.status, StatusCode::BAD_REQUEST);
    assert_eq!(text_of(&d), "path traversal is not allowed");
    assert!(audit_lines("s-dots").is_empty());
}

#[tokio::test]
async fn range_in_cidr_allows_literal_dial() {
    let r = rig(
        vec![range_entry("s-range")],
        MapResolver::with("x.test", &["93.184.216.34"]),
        false,
    );
    let token = token_for(&r, &["s-range"]);
    let a = allow(
        run(
            &r,
            meta("/s-range/203.0.113.5:8080/db/x", Some(&token), Some(b"")),
        )
        .await,
    );
    assert_eq!(a.dial, sock(&["203.0.113.5"], 8080));
    assert_eq!(a.authority, "203.0.113.5:8080");
    assert_eq!(a.path_and_query, "/db/x");
    assert_eq!(r.resolver.lookups.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn range_out_of_cidr_denied_403_not_admitted() {
    let r = rig(
        vec![range_entry("s-range-out")],
        MapResolver::with("x.test", &["93.184.216.34"]),
        false,
    );
    let token = token_for(&r, &["s-range-out"]);
    let d = deny(
        run(
            &r,
            meta("/s-range-out/198.51.100.1:8080/x", Some(&token), Some(b"")),
        )
        .await,
    );
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(text_of(&d), "destination not allowed");
    assert_eq!(d.reason, Reason::NotAdmitted);
    let lines = audit_lines("s-range-out");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("dest=198.51.100.1:8080 decision=denied reason=not_admitted"),
        "{}",
        lines[0]
    );
}

#[tokio::test]
async fn static_literal_ip_denied_403_without_secret_read() {
    let r = rig(
        vec![host_entry(
            "s-literal",
            "127.0.0.1",
            8080,
            "header".into(),
            true,
        )],
        MapResolver::with("x.test", &["93.184.216.34"]),
        false,
    );
    let token = token_for(&r, &["s-literal"]);
    let d = deny(run(&r, meta("/s-literal/x", Some(&token), Some(b""))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(text_of(&d), "destination not allowed");
    assert_eq!(d.reason, Reason::DenyList);
    assert_eq!(r.store.reads(), 0);
}

#[tokio::test]
async fn static_all_denied_answer_is_403_and_counts_dns_denied() {
    let r = rig(
        vec![host_entry(
            "s-alldenied",
            "bad.test",
            443,
            "header".into(),
            true,
        )],
        MapResolver::with("bad.test", &["127.0.0.1", "169.254.169.254"]),
        false,
    );
    let token = token_for(&r, &["s-alldenied"]);
    let before = dns_denied_total();
    let d = deny(run(&r, meta("/s-alldenied/x", Some(&token), Some(b""))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(text_of(&d), "destination not allowed");
    assert_eq!(d.reason, Reason::DenyList);
    assert!(dns_denied_total() > before);
    let lines = audit_lines("s-alldenied");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("dest=bad.test:443 decision=denied reason=deny_list"),
        "{}",
        lines[0]
    );
}

#[tokio::test]
async fn static_all_ipv6_answer_reason_not_ipv4() {
    let r = rig(
        vec![host_entry("s-v6", "v6.test", 443, "header".into(), false)],
        MapResolver::with("v6.test", &["2001:db8::1"]),
        false,
    );
    let d = deny(run(&r, meta("/s-v6/x", None, Some(b""))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::NotIpv4);
}

#[tokio::test]
async fn static_mixed_answer_keeps_survivors_in_order() {
    let r = rig(
        vec![host_entry(
            "s-mixed",
            "mix.test",
            443,
            "header".into(),
            false,
        )],
        MapResolver::with(
            "mix.test",
            &["93.184.216.40", "127.0.0.1", "2001:db8::1", "93.184.216.34"],
        ),
        false,
    );
    let a = allow(run(&r, meta("/s-mixed/x", None, Some(b""))).await);
    assert_eq!(a.dial, sock(&["93.184.216.40", "93.184.216.34"], 443));
}

#[tokio::test]
async fn static_cluster_local_name_exempt_from_ipv4_deny_but_not_ipv6() {
    let name = "svc-a.ns.svc.cluster.local";
    let r = rig(
        vec![host_entry("s-cluster", name, 80, "header".into(), false)],
        MapResolver::with(name, &["127.0.0.1", "2001:db8::1"]),
        false,
    );
    let a = allow(run(&r, meta("/s-cluster/x", None, Some(b""))).await);
    assert_eq!(a.dial, sock(&["127.0.0.1"], 80));
    let r6 = rig(
        vec![host_entry("s-cluster6", name, 80, "header".into(), false)],
        MapResolver::with(name, &["2001:db8::1"]),
        false,
    );
    let d = deny(run(&r6, meta("/s-cluster6/x", None, Some(b""))).await);
    assert_eq!(d.reason, Reason::NotIpv4);
}

#[tokio::test]
async fn static_dns_failure_is_502_dns_failed_error_line() {
    let r = rig(
        vec![host_entry(
            "s-nodns",
            "gone.test",
            443,
            "header".into(),
            false,
        )],
        MapResolver::with("other.test", &["93.184.216.34"]),
        false,
    );
    let d = deny(run(&r, meta("/s-nodns/x", None, Some(b""))).await);
    assert_eq!(d.status, StatusCode::BAD_GATEWAY);
    assert_eq!(text_of(&d), "upstream request failed");
    assert_eq!(d.reason, Reason::DnsFailed);
    let lines = audit_lines("s-nodns");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("dest=gone.test:443 decision=error reason=dns_failed"),
        "{}",
        lines[0]
    );
}

#[tokio::test]
async fn static_secret_store_down_wins_over_denied_destination() {
    let r = rig(
        vec![host_entry("s-down", "bad.test", 443, "header".into(), true)],
        MapResolver::with("bad.test", &["127.0.0.1"]),
        true,
    );
    let token = token_for(&r, &["s-down"]);
    let d = deny(run(&r, meta("/s-down/x", Some(&token), Some(b""))).await);
    assert_eq!(d.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(matches!(
        d.body,
        DenyBody::Coded {
            code: "secret_store_unavailable",
            ..
        }
    ));
    assert_eq!(r.store.reads(), 1);
    assert_eq!(r.resolver.lookups.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn allow_and_deny_debug_never_contain_the_secret() {
    let r = rig(
        vec![host_entry(
            "s-debug",
            "api.test",
            443,
            "header".into(),
            true,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let token = token_for(&r, &["s-debug"]);
    let verdict = run(&r, meta("/s-debug/x", Some(&token), Some(b""))).await;
    let text = format!("{verdict:?}");
    assert!(!text.contains(SECRET), "{text}");
    let down = rig(
        vec![host_entry(
            "s-debug2",
            "api.test",
            443,
            "header".into(),
            true,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        true,
    );
    let token = token_for(&down, &["s-debug2"]);
    let text = format!(
        "{:?}",
        run(&down, meta("/s-debug2/x", Some(&token), Some(b""))).await
    );
    assert!(!text.contains(SECRET), "{text}");
}

#[test]
fn remove_dot_segments_table() {
    use super::remove_dot_segments as rm;
    for (input, want) in [
        ("/a/./b", "/a/b"),
        ("/a/%2e/b", "/a/b"),
        ("/a/%2E/b", "/a/b"),
        ("/./a", "/a"),
        ("/a/.", "/a/"),
        ("/a/b/%2e", "/a/b/"),
        ("/.", "/"),
        ("/a/./././b", "/a/b"),
        ("/a//b", "/a//b"),
        ("/a/b.c/.d/e.", "/a/b.c/.d/e."),
        ("/a/%2e%2ex/b", "/a/%2e%2ex/b"),
        ("/", "/"),
        ("", ""),
    ] {
        assert_eq!(rm(input), want, "{input}");
    }
}

#[tokio::test]
async fn static_dot_segments_are_removed_from_the_upstream_path() {
    let r = rig(
        vec![host_entry("s-dot", "api.test", 443, "header".into(), false)],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    for (target, want) in [
        ("/s-dot/a/./b", "/a/b"),
        ("/s-dot/a/%2e/b", "/a/b"),
        ("/s-dot/a/%2E/b?x=1", "/a/b?x=1"),
        ("/s-dot/a/b/.", "/a/b/"),
        ("/s-dot/./a?x=./", "/a?x=./"),
    ] {
        let a = allow(run(&r, meta(target, None, None)).await);
        assert_eq!(a.path_and_query, want, "{target}");
    }
    // `..` is still the traversal refusal, however spelled.
    for target in ["/s-dot/a/../b", "/s-dot/a/%2e%2e/b", "/s-dot/a/.%2e/b"] {
        let d = deny(run(&r, meta(target, None, None)).await);
        assert_eq!(d.status, StatusCode::BAD_REQUEST, "{target}");
    }
}

#[tokio::test]
async fn range_dot_segments_are_removed_after_the_destination() {
    let r = rig(
        vec![range_entry("s-rdot")],
        MapResolver::with("x.test", &["93.184.216.34"]),
        false,
    );
    let token = token_for(&r, &["s-rdot"]);
    let a = allow(
        run(
            &r,
            meta("/s-rdot/203.0.113.5:8080/db/./x", Some(&token), Some(b"")),
        )
        .await,
    );
    assert_eq!(a.authority, "203.0.113.5:8080");
    assert_eq!(a.path_and_query, "/db/x");
}

#[tokio::test]
async fn static_cluster_and_host_header() {
    let mut plain = host_entry("s-plain", "svc.ns", 80, "header".into(), false);
    plain["scheme"] = serde_json::json!("http");
    let mut odd = host_entry("s-odd", "svc.ns", 8080, "header".into(), false);
    odd["scheme"] = serde_json::json!("http");
    let r = rig(
        vec![
            host_entry("s-tls", "api.test", 443, "header".into(), false),
            host_entry("s-tls-odd", "api.test", 8443, "header".into(), false),
            plain,
            odd,
        ],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    r.resolver
        .map
        .lock()
        .unwrap()
        .insert("svc.ns".into(), vec!["93.184.216.35".parse().unwrap()]);
    for (target, cluster, host) in [
        ("/s-tls/x", Cluster::Tls, "api.test"),
        ("/s-tls-odd/x", Cluster::Tls, "api.test:8443"),
        ("/s-plain/x", Cluster::Plain, "svc.ns"),
        ("/s-odd/x", Cluster::Plain, "svc.ns:8080"),
    ] {
        let a = allow(run(&r, meta(target, None, None)).await);
        assert_eq!(Cluster::of(&a), cluster, "{target}");
        assert_eq!(a.host_header(), host, "{target}");
    }
}

#[tokio::test]
async fn static_needs_body_for_basic_and_json_body_reads_no_secret() {
    let r = rig(
        vec![
            host_entry(
                "s-basic",
                "api.test",
                443,
                serde_json::json!({"type": "basic", "username_field": "user"}),
                true,
            ),
            host_entry(
                "s-json",
                "api.test",
                443,
                serde_json::json!({"type": "json_body", "field": "key"}),
                true,
            ),
        ],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    for id in ["s-basic", "s-json"] {
        let token = token_for(&r, &[id]);
        let a = allow(run(&r, meta(&format!("/{id}/x"), Some(&token), None)).await);
        assert!(a.needs_body && a.dial.is_empty() && a.cap.is_none(), "{id}");
        assert!(a.body.is_none() && a.set_headers.is_empty(), "{id}");
    }
    assert_eq!(r.store.reads(), 0);
    assert_eq!(r.resolver.lookups.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn needs_body_still_checks_the_token_and_path_first() {
    let r = rig(
        vec![host_entry(
            "s-nb",
            "api.test",
            443,
            serde_json::json!({"type": "body", "field": "f"}),
            true,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let d = deny(run(&r, meta("/s-nb/x", None, None)).await);
    assert_eq!(d.status, StatusCode::UNAUTHORIZED);
    let token = token_for(&r, &["s-nb"]);
    let d = deny(run(&r, meta("/s-nb/a/../x", Some(&token), None)).await);
    assert_eq!(d.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.store.reads(), 0);
}

#[tokio::test]
async fn metrics_entry_matches_the_handlers_label() {
    let r = rig(
        vec![host_entry("s-met", "api.test", 443, "header".into(), true)],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let ctx = DecisionCtx::new(&r.state);
    let token = token_for(&r, &["s-met"]);
    let id = uuid::Uuid::new_v4();
    let targets = [
        ("/s-met/x", Some(token.as_str())),
        ("/s-met/x", None),
        ("/s-met/a/../x", Some(token.as_str())),
        ("/nothing/x", None),
        (&format!("/s/{id}/x"), None),
        ("/s-met/x?k=1", None),
    ];
    for (target, tok) in targets {
        let m = meta(target, tok, Some(b""));
        let path = target.split('?').next().unwrap();
        let want = crate::proxy::entry_label(&r.state, path);
        let v = super::super::decide(&ctx, m.clone()).await;
        assert_eq!(super::super::metrics_entry(&ctx, &m, &v), want, "{target}");
    }
    let m = meta("/nothing/x", None, None);
    let v = super::super::decide(&ctx, m.clone()).await;
    assert_eq!(super::super::metrics_entry(&ctx, &m, &v), "none");
    let m = meta(&format!("/s/{id}/x"), None, None);
    let v = super::super::decide(&ctx, m.clone()).await;
    assert_eq!(super::super::metrics_entry(&ctx, &m, &v), "dynamic");
}

#[tokio::test]
async fn static_and_range_path_equals_what_the_url_parser_sends() {
    let r = rig(
        vec![
            host_entry("s-ser", "api.test", 443, "header".into(), false),
            range_entry("s-rser"),
        ],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let token = token_for(&r, &["s-rser"]);
    let rests = [
        "/a/é/b",
        "/a/%c3%a9",
        "/a//b",
        "/a%2Fb",
        "/a%2fb",
        "/a%252Fb",
        "/a/b/",
        "/a/./b",
        "/a/%2e/b",
        "/a/b/.",
        "/a b/\"<>",
        "/q?x=a+b&y=%2F&z=é",
        "/q?k=./",
    ];
    for rest in rests {
        let a = allow(run(&r, meta(&format!("/s-ser{rest}"), None, None)).await);
        let url = reqwest::Url::parse(&format!("https://api.test:443{rest}")).unwrap();
        let mut sent = url.path().to_string();
        if let Some(q) = url.query() {
            sent.push('?');
            sent.push_str(q);
        }
        assert_eq!(a.path_and_query, sent, "{rest}");
        let a = allow(
            run(
                &r,
                meta(
                    &format!("/s-rser/203.0.113.5:8080{rest}"),
                    Some(&token),
                    Some(b""),
                ),
            )
            .await,
        );
        let url = reqwest::Url::parse(&format!("https://203.0.113.5:8080{rest}")).unwrap();
        let mut sent = url.path().to_string();
        if let Some(q) = url.query() {
            sent.push('?');
            sent.push_str(q);
        }
        assert_eq!(a.path_and_query, sent, "range {rest}");
    }
    let a = allow(run(&r, meta("/s-ser/a/é/b", None, None)).await);
    assert_eq!(a.path_and_query, "/a/%C3%A9/b");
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

fn scope_of(targets: serde_json::Value) -> Arc<crate::TargetScope> {
    Arc::new(crate::TargetScope::parse(&serde_json::json!({ "targets": targets })).unwrap())
}

fn scoped_token(rig: &Rig, creds: &[&str], targets: serde_json::Value) -> String {
    let creds: Vec<CredentialId> = creds
        .iter()
        .map(|c| CredentialId((*c).to_string()))
        .collect();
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
                scope: scope_of(targets),
            },
        )
        .unwrap()
}

fn with_requests(mut entry: serde_json::Value, requests: serde_json::Value) -> serde_json::Value {
    entry["requests"] = requests;
    entry
}

fn meta_with(
    method: Method,
    target: &str,
    token: &str,
    extra: &[(&'static str, &'static str)],
) -> RequestMeta {
    let mut m = meta(target, Some(token), Some(b""));
    m.method = method;
    for (k, v) in extra {
        m.headers
            .insert(HeaderName::from_static(k), HeaderValue::from_static(v));
    }
    m
}

fn refusals(reason: &str, layer: &str) -> f64 {
    let series =
        format!("kubeclaw_broker_scope_refusals_total{{reason=\"{reason}\",layer=\"{layer}\"}}");
    crate::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{series} ")))
        .map_or(0.0, |v| v.parse().unwrap())
}

fn events_for(entry: &str) -> Vec<crate::egress_report::Event> {
    crate::egress_report::installed()
        .unwrap()
        .snapshot()
        .into_iter()
        .filter(|e| e.entry == entry)
        .collect()
}

fn removed(a: &super::super::Allow) -> Vec<&str> {
    a.remove_headers.iter().map(|n| n.as_str()).collect()
}

#[tokio::test]
async fn a_scoped_token_to_an_in_scope_host_is_allowed() {
    let _s = serial().await;
    let r = rig(
        vec![host_entry("sc-in", "api.test", 443, "header".into(), true)],
        MapResolver::with("api.test", &["93.184.216.34", "93.184.216.35"]),
        false,
    );
    let scoped = scoped_token(&r, &["sc-in"], serde_json::json!([{"host": "api.test"}]));
    let a = allow(run(&r, meta("/sc-in/v1/x", Some(&scoped), Some(b""))).await);
    // The same Allow fields as the unscoped sibling below.
    let plain = token_for(&r, &["sc-in"]);
    let b = allow(run(&r, meta("/sc-in/v1/x", Some(&plain), Some(b""))).await);
    assert_eq!(a.dial, sock(&["93.184.216.34", "93.184.216.35"], 443));
    assert_eq!(a.dial, b.dial);
    assert_eq!(a.authority, b.authority);
    assert_eq!(a.path_and_query, b.path_and_query);
    assert_eq!(a.set_headers, b.set_headers);
    assert_eq!(a.actor.as_ref().unwrap().scope_root, ROOT);
    assert_eq!(b.actor.as_ref().unwrap().scope_root, "");
}

#[tokio::test]
async fn unscoped_token_decisions_are_unchanged() {
    let r = rig(
        vec![host_entry("sc-un", "api.test", 8443, "header".into(), true)],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let t = token_for(&r, &["sc-un"]);
    let a = allow(run(&r, meta("/sc-un/v1/x?q=1", Some(&t), Some(b""))).await);
    assert_eq!(a.route, Route::Static);
    assert_eq!(a.dial, sock(&["93.184.216.34"], 8443));
    assert_eq!(a.scheme, Scheme::Tls);
    assert_eq!(a.authority, "api.test:8443");
    assert_eq!(a.path_and_query, "/v1/x?q=1");
    assert_eq!(a.audit.dest, "api.test:8443");
    assert_eq!(a.set_headers.len(), 1);
    assert!(!removed(&a).contains(&"x-http-method-override"));
    assert!(audit_lines("sc-un").is_empty());
}

#[tokio::test]
async fn a_scoped_token_to_another_host_is_out_of_scope_and_reads_no_secret_and_resolves_nothing() {
    let _s = serial().await;
    let r = rig(
        vec![host_entry("sc-oos", "api.test", 443, "header".into(), true)],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let t = scoped_token(
        &r,
        &["sc-oos"],
        serde_json::json!([{"host": "other.example.com"}]),
    );
    let before = refusals("out_of_scope", "scope");
    let d = deny(
        run(
            &r,
            meta("/sc-oos/api/secret-token-123?q=x", Some(&t), Some(b"")),
        )
        .await,
    );
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::OutOfScope);
    assert_eq!(text_of(&d), "destination outside the task target scope");
    assert_eq!(r.store.reads(), 0);
    assert_eq!(r.resolver.lookups.load(Ordering::SeqCst), 0);
    assert_eq!(
        audit_lines("sc-oos"),
        vec![format!("kubeclaw-broker: audit principal=user:alice workload=00000000-0000-0000-0000-000000000001 entry=sc-oos dest=api.test:443 decision=denied reason=out_of_scope scope_root={ROOT}")]
    );
    let ev = events_for("sc-oos");
    assert_eq!((ev.len(), ev[0].reason), (1, "out_of_scope"));
    assert_eq!(refusals("out_of_scope", "scope") - before, 1.0);
}

#[tokio::test]
async fn a_refused_scope_port_is_out_of_scope() {
    let _s = serial().await;
    let r = rig(
        vec![host_entry(
            "sc-port",
            "api.test",
            443,
            "header".into(),
            true,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let t = scoped_token(
        &r,
        &["sc-port"],
        serde_json::json!([{"host": "api.test", "ports": [8443]}]),
    );
    let d = deny(run(&r, meta("/sc-port/x", Some(&t), Some(b""))).await);
    assert_eq!(d.reason, Reason::OutOfScope);
    assert_eq!(
        (r.store.reads(), r.resolver.lookups.load(Ordering::SeqCst)),
        (0, 0)
    );
}

#[tokio::test]
async fn scoped_dial_list_carries_the_dial_port() {
    let _s = serial().await;
    let r = rig(
        vec![host_entry("sc-dp", "api.test", 8443, "header".into(), true)],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let t = scoped_token(
        &r,
        &["sc-dp"],
        serde_json::json!([{"host": "api.test", "ports": [8443]}]),
    );
    let a = allow(run(&r, meta("/sc-dp/x", Some(&t), Some(b""))).await);
    assert_eq!(a.dial, sock(&["93.184.216.34"], 8443));
}

#[tokio::test]
async fn catalog_and_scope_rules_both_apply() {
    let _s = serial().await;
    let catalog_rules = serde_json::json!({"deny": [{"methods": ["*"], "path": "/admin/**"}]});
    let r = rig(
        vec![with_requests(
            host_entry("sc-both", "api.test", 443, "header".into(), true),
            catalog_rules,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let scope_rules = serde_json::json!([{"host": "api.test",
        "requests": {"deny": [{"methods": ["POST"], "path": "/**"}]}}]);
    let t = scoped_token(&r, &["sc-both"], scope_rules);
    allow(run(&r, meta("/sc-both/v1/x", Some(&t), Some(b""))).await);
    let (cat0, scope0) = (
        refusals("path_not_allowed", "catalog"),
        refusals("path_not_allowed", "scope"),
    );
    // The catalog layer alone refuses a GET of /admin.
    let d = deny(run(&r, meta("/sc-both/admin/x", Some(&t), Some(b""))).await);
    assert_eq!(d.reason, Reason::PathNotAllowed);
    assert_eq!(text_of(&d), "request not allowed by entry policy");
    assert_eq!(refusals("path_not_allowed", "catalog") - cat0, 1.0);
    // The scope layer alone refuses a POST the catalog lets through.
    let d = deny(run(&r, meta_with(Method::POST, "/sc-both/v1/x", &t, &[])).await);
    assert_eq!(text_of(&d), "request not allowed by the task target scope");
    // Both refuse a POST of /admin: the scope is read first (TS14).
    let d = deny(run(&r, meta_with(Method::POST, "/sc-both/admin/x", &t, &[])).await);
    assert_eq!(text_of(&d), "request not allowed by the task target scope");
    assert_eq!(refusals("path_not_allowed", "scope") - scope0, 2.0);
    let lines = audit_lines("sc-both");
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].ends_with(&format!(
        "reason=path_not_allowed scope_root={ROOT} layer=catalog method=GET rule=deny:0"
    )));
    assert!(lines[1].ends_with(&format!(
        "reason=path_not_allowed scope_root={ROOT} layer=scope method=POST rule=deny:0"
    )));
    assert!(lines[2].contains("layer=scope method=POST rule=deny:0"));
    assert_eq!(
        r.store.reads(),
        1,
        "only the allowed request read the secret"
    );
}

#[tokio::test]
async fn hygiene_on_an_entry_with_both_layers_reports_the_scope_layer() {
    let _s = serial().await;
    let catalog_rules = serde_json::json!({"deny": [{"methods": ["*"], "path": "/admin/**"}]});
    let r = rig(
        vec![with_requests(
            host_entry("sc-hyg2", "api.test", 443, "header".into(), true),
            catalog_rules,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let with_rules = scoped_token(
        &r,
        &["sc-hyg2"],
        serde_json::json!([{"host": "api.test",
            "requests": {"deny": [{"methods": ["POST"], "path": "/**"}]}}]),
    );
    let d = deny(run(&r, meta("/sc-hyg2/a/../b", Some(&with_rules), Some(b""))).await);
    // A `..` never reaches the matcher: the path route's own traversal check answers first.
    assert_eq!(d.status, StatusCode::BAD_REQUEST);
    let d = deny(run(&r, meta("/sc-hyg2/a%2fb", Some(&with_rules), Some(b""))).await);
    assert_eq!(d.reason, Reason::PathNotAllowed);
    assert_eq!(text_of(&d), "request not allowed by the task target scope");
    // A scope without rules leaves the entry's rules as the only layer.
    let plain = scoped_token(&r, &["sc-hyg2"], serde_json::json!([{"host": "api.test"}]));
    let d = deny(run(&r, meta("/sc-hyg2/a%2fb", Some(&plain), Some(b""))).await);
    assert_eq!(text_of(&d), "request not allowed by entry policy");
}

#[tokio::test]
async fn a_host_entry_without_a_credential_is_not_scope_enforced() {
    let _s = serial().await;
    // No credential_ref: the entry verifies no token, so a scoped token it never reads does not scope the request.
    let r = rig(
        vec![host_entry(
            "sc-nocred",
            "api.test",
            443,
            "header".into(),
            false,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let t = scoped_token(
        &r,
        &["sc-nocred"],
        serde_json::json!([{"host": "other.example.com"}]),
    );
    let a = allow(run(&r, meta("/sc-nocred/x", Some(&t), Some(b""))).await);
    assert_eq!(a.dial, sock(&["93.184.216.34"], 443));
}

#[tokio::test]
async fn method_override_headers_are_removed_when_rules_apply() {
    let _s = serial().await;
    let rules = serde_json::json!({"deny": [{"methods": ["DELETE"], "path": "/**"}]});
    let r = rig(
        vec![with_requests(
            host_entry("sc-ovr", "api.test", 443, "header".into(), true),
            rules,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let t = token_for(&r, &["sc-ovr"]);
    let hdrs = [
        ("x-http-method-override", "DELETE"),
        ("x-http-method", "DELETE"),
        ("x-method-override", "DELETE"),
    ];
    let a = allow(run(&r, meta_with(Method::POST, "/sc-ovr/x", &t, &hdrs)).await);
    let gone = removed(&a);
    for (name, _) in hdrs {
        assert!(gone.contains(&name), "{name} not removed: {gone:?}");
    }
}

#[tokio::test]
async fn method_override_headers_are_kept_when_no_rule_applies() {
    let r = rig(
        vec![host_entry(
            "sc-keep",
            "api.test",
            443,
            "header".into(),
            true,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let t = token_for(&r, &["sc-keep"]);
    let hdrs = [("x-http-method-override", "DELETE")];
    let a = allow(run(&r, meta_with(Method::POST, "/sc-keep/x", &t, &hdrs)).await);
    assert!(!removed(&a).contains(&"x-http-method-override"));
}

#[tokio::test]
async fn hygiene_refusal_precedes_the_secret_read() {
    let _s = serial().await;
    let rules = serde_json::json!({"allow": [{"methods": ["*"], "path": "/**"}]});
    let r = rig(
        vec![with_requests(
            host_entry("sc-hyg", "api.test", 443, "header".into(), true),
            rules,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let t = scoped_token(&r, &["sc-hyg"], serde_json::json!([{"host": "api.test"}]));
    let d = deny(run(&r, meta("/sc-hyg/a%2Fb", Some(&t), Some(b""))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::PathNotAllowed);
    assert_eq!(
        (r.store.reads(), r.resolver.lookups.load(Ordering::SeqCst)),
        (0, 0)
    );
    let lines = audit_lines("sc-hyg");
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].ends_with("layer=catalog method=GET rule=hygiene:encoded_separator"),
        "{lines:?}"
    );
}

#[tokio::test]
async fn the_checked_list_is_the_dialled_list() {
    let _s = serial().await;
    // A resolver whose answer holds an address outside the scope's CIDR: only the in-scope one is dialled, from the one
    // lookup that was made.
    let r = rig(
        vec![host_entry("sc-chk", "api.test", 443, "header".into(), true)],
        MapResolver::with("api.test", &["93.184.216.34", "8.8.8.8"]),
        false,
    );
    let t = scoped_token(
        &r,
        &["sc-chk"],
        serde_json::json!([{"cidr": "93.184.216.0/24"}]),
    );
    let a = allow(run(&r, meta("/sc-chk/x", Some(&t), Some(b""))).await);
    assert_eq!(a.dial, sock(&["93.184.216.34"], 443));
    assert_eq!(r.resolver.lookups.load(Ordering::SeqCst), 1);
    // No survivor in the CIDR: out of scope, after the resolve.
    let r2 = rig(
        vec![host_entry(
            "sc-chk2",
            "api.test",
            443,
            "header".into(),
            true,
        )],
        MapResolver::with("api.test", &["8.8.8.8"]),
        false,
    );
    let t2 = scoped_token(
        &r2,
        &["sc-chk2"],
        serde_json::json!([{"cidr": "93.184.216.0/24"}]),
    );
    let d = deny(run(&r2, meta("/sc-chk2/x", Some(&t2), Some(b""))).await);
    assert_eq!(d.reason, Reason::OutOfScope);
}

#[tokio::test]
async fn an_empty_filtered_list_is_out_of_scope_and_a_path_denial_is_path_not_allowed() {
    let _s = serial().await;
    let r = rig(
        vec![host_entry(
            "sc-empty",
            "api.test",
            443,
            "header".into(),
            true,
        )],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    // The resolved address lies in a CIDR target whose rules deny this request.
    let t = scoped_token(
        &r,
        &["sc-empty"],
        serde_json::json!([{"cidr": "93.184.216.0/24",
            "requests": {"deny": [{"methods": ["*"], "path": "/v1/**"}]}}]),
    );
    let d = deny(run(&r, meta("/sc-empty/v1/x", Some(&t), Some(b""))).await);
    assert_eq!(d.reason, Reason::PathNotAllowed);
    assert_eq!(text_of(&d), "request not allowed by the task target scope");
}

#[tokio::test]
async fn range_literal_is_checked_against_cidr_targets() {
    let _s = serial().await;
    let r = rig(
        vec![range_entry("sc-range")],
        MapResolver::with("x.test", &["93.184.216.34"]),
        false,
    );
    let t = scoped_token(
        &r,
        &["sc-range"],
        serde_json::json!([{"cidr": "203.0.113.0/28", "ports": [8080]}]),
    );
    let a = allow(
        run(
            &r,
            meta("/sc-range/203.0.113.5:8080/db", Some(&t), Some(b"")),
        )
        .await,
    );
    assert_eq!(a.dial, sock(&["203.0.113.5"], 8080));
    let d = deny(
        run(
            &r,
            meta("/sc-range/203.0.113.200:8080/db", Some(&t), Some(b"")),
        )
        .await,
    );
    assert_eq!(d.reason, Reason::OutOfScope);
    assert_eq!(r.resolver.lookups.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_ip_literal_host_entry_matches_only_cidr_targets() {
    let _s = serial().await;
    let r = rig(
        vec![host_entry(
            "sc-lit",
            "93.184.216.34",
            443,
            "header".into(),
            true,
        )],
        MapResolver::with("x.test", &["8.8.8.8"]),
        false,
    );
    let by_name = scoped_token(&r, &["sc-lit"], serde_json::json!([{"host": "api.test"}]));
    let d = deny(run(&r, meta("/sc-lit/x", Some(&by_name), Some(b""))).await);
    assert_eq!(d.reason, Reason::OutOfScope);
    let by_cidr = scoped_token(
        &r,
        &["sc-lit"],
        serde_json::json!([{"cidr": "93.184.216.0/24"}]),
    );
    let a = allow(run(&r, meta("/sc-lit/x", Some(&by_cidr), Some(b""))).await);
    assert_eq!(a.dial, sock(&["93.184.216.34"], 443));
}

#[tokio::test]
async fn refusal_audit_lines_never_carry_the_request_path() {
    let _s = serial().await;
    let rules = serde_json::json!({"deny": [{"methods": ["*"], "path": "/api/**"}]});
    let r = rig(
        vec![
            host_entry("sc-np-a", "api.test", 443, "header".into(), true),
            with_requests(
                host_entry("sc-np-b", "api.test", 443, "header".into(), true),
                rules,
            ),
        ],
        MapResolver::with("api.test", &["93.184.216.34"]),
        false,
    );
    let t_a = scoped_token(
        &r,
        &["sc-np-a"],
        serde_json::json!([{"host": "no.example.com"}]),
    );
    let t_b = scoped_token(&r, &["sc-np-b"], serde_json::json!([{"host": "api.test"}]));
    for (entry, token) in [("sc-np-a", &t_a), ("sc-np-b", &t_b)] {
        let target = format!("/{entry}/api/secret-token-123?q=x");
        let d = deny(run(&r, meta(&target, Some(token), Some(b""))).await);
        assert_eq!(d.status, StatusCode::FORBIDDEN);
        let lines = audit_lines(entry);
        assert_eq!(lines.len(), 1, "{lines:?}");
        let ev = events_for(entry);
        assert_eq!(ev.len(), 1);
        for text in [
            lines[0].clone(),
            ev[0].dest.clone(),
            format!("{:?}", d.body),
        ] {
            assert!(
                !text.contains("secret-token-123") && !text.contains("q=x"),
                "{text}"
            );
        }
    }
}
