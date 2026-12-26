//! Unit tests of the WebSocket decision. Each asserts the `Verdict` and the `ws` audit line it emitted.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use zeroize::Zeroizing;

use super::super::{
    testkit, Allow, CapKind, DecisionCtx, Deny, DenyBody, Mode, RequestMeta, Route, Scheme, Verdict,
};
use crate::catalog::{Catalog, CredentialId};
use crate::connect::{Resolver, MAX_TUNNELS_PER_ENTRY};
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

fn ws_entry(
    id: &str,
    host: &str,
    position: serde_json::Value,
    opted_in: bool,
) -> serde_json::Value {
    let mut e = serde_json::json!({
        "id": id, "host": host, "port": 443, "position": position, "base_url_envs": {},
        "credential_ref": {"kind": "Secret", "name": "s", "key": "k"},
    });
    if opted_in {
        e["websocket"] = serde_json::json!(true);
    }
    e
}

struct Rig {
    state: Arc<crate::proxy::AppState>,
    ring: KeyRing,
    store: Arc<CountingStore>,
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
        resolver,
        store.clone(),
    );
    Rig { state, ring, store }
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
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert("sec-websocket-key", HeaderValue::from_static("k"));
    headers.insert("x-client", HeaderValue::from_static("keep"));
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer client-own"),
    );
    if let Some(t) = token {
        headers.insert(
            HeaderName::from_static("x-kubeclaw-token"),
            HeaderValue::from_str(t).unwrap(),
        );
    }
    RequestMeta {
        mode: Mode::WebSocket,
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

fn audit_lines(entry: &str) -> Vec<String> {
    let needle = format!(" entry={entry} ");
    crate::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains("tunnel_audit event=ws ") && l.contains(&needle))
        .cloned()
        .collect()
}

fn good() -> Arc<MapResolver> {
    MapResolver::with("ws.t.test", &["93.184.216.34"])
}

#[tokio::test]
async fn ws_allow_pins_one_address_and_cap() {
    let r = rig(
        vec![ws_entry("w-ok", "ws.t.test", "header".into(), true)],
        good(),
        false,
    );
    let t = token_for(&r, &["w-ok"]);
    let a = allow(run(&r, meta("/w-ok/chat", Some(&t))).await);
    assert_eq!(a.route, Route::WebSocket);
    assert_eq!(a.scheme, Scheme::Tls);
    assert_eq!(a.dial, vec!["93.184.216.34:443".parse().unwrap()]);
    assert_eq!(a.authority, "ws.t.test:443");
    assert_eq!(a.dial_host(), "ws.t.test");
    assert_eq!(a.path_and_query, "/chat");
    assert_eq!(a.audit.dest, "93.184.216.34:443");
    assert_eq!(a.actor.as_ref().unwrap().principal, "user:alice");
    let cap = a.cap.as_ref().expect("a slot");
    assert_eq!(cap.kind, CapKind::WebSocket);
    assert_eq!(cap.key, "w-ok");
    assert_eq!(r.state.ws_concurrency.tracked_keys(), 1);
    // The allowed and close lines belong to the data plane.
    assert!(audit_lines("w-ok").is_empty());
}

#[tokio::test]
async fn ws_not_host_entry_403_audit_path() {
    let _ = crate::proxy::LOG_LINES.get_or_init(Default::default);
    let range = serde_json::json!({
        "id": "w-range", "cidr": "203.0.113.0/24", "ports": [8080], "position": "header", "base_url_envs": {}
    });
    let catalog = Catalog::from_json(&serde_json::json!({ "entries": [range] })).unwrap();
    let mut entries = catalog.entries;
    entries[0].websocket = true;
    let ring = KeyRing::generate("k1");
    let state = testkit::state_with_ranges(
        entries,
        &["10.96.0.0/12".parse().unwrap()],
        ring.clone(),
        good(),
        CountingStore::new(false),
    );
    let m = meta("/w-range/x", None);
    let v = super::super::decide(&DecisionCtx::new(&state), m).await;
    let d = deny(v);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.body, DenyBody::Text("destination not allowed"));
    assert_eq!(d.reason, Reason::NotAdmitted);
    let lines = audit_lines("w-range");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].ends_with("principal=anonymous workload=- entry=w-range dest=/w-range/x decision=denied reason=not_admitted"),
        "{lines:?}"
    );
}

#[tokio::test]
async fn ws_not_opted_in_403() {
    let r = rig(
        vec![ws_entry("w-no", "ws.t.test", "header".into(), false)],
        good(),
        false,
    );
    let t = token_for(&r, &["w-no"]);
    let d = deny(run(&r, meta("/w-no/chat", Some(&t))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.body, DenyBody::Text("destination not allowed"));
    assert_eq!(d.reason, Reason::NotAdmitted);
    let lines = audit_lines("w-no");
    assert!(
        lines[0].ends_with("entry=w-no dest=ws.t.test:443 decision=denied reason=not_admitted"),
        "{lines:?}"
    );
    assert_eq!(r.store.reads(), 0);
    assert_eq!(r.state.ws_concurrency.tracked_keys(), 0);
}

#[tokio::test]
async fn ws_unknown_path_404() {
    let r = rig(
        vec![ws_entry("w-404", "ws.t.test", "header".into(), true)],
        good(),
        false,
    );
    let d = deny(run(&r, meta("/nope/chat", None)).await);
    assert_eq!(d.status, StatusCode::NOT_FOUND);
    assert_eq!(d.body, DenyBody::Text("no catalog entry for this path"));
    assert_eq!(d.reason, Reason::NotAdmitted);
    assert_eq!(d.entry_label, None);
}

#[tokio::test]
async fn ws_token_refusals_use_ws_audit_variant() {
    let r = rig(
        vec![ws_entry("w-tok", "ws.t.test", "header".into(), true)],
        good(),
        false,
    );
    let none = deny(run(&r, meta("/w-tok/chat", None)).await);
    assert_eq!(none.status, StatusCode::UNAUTHORIZED);
    assert_eq!(none.reason, Reason::NoCredential);
    let bad = deny(run(&r, meta("/w-tok/chat", Some("not-a-jwt"))).await);
    assert_eq!(bad.status, StatusCode::UNAUTHORIZED);
    assert_eq!(bad.reason, Reason::InvalidToken);
    let other = token_for(&r, &["something-else"]);
    let wrong = deny(run(&r, meta("/w-tok/chat", Some(&other))).await);
    assert_eq!(wrong.status, StatusCode::FORBIDDEN);
    assert_eq!(wrong.reason, Reason::NotAdmitted);
    let lines = audit_lines("w-tok");
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].ends_with("principal=anonymous workload=- entry=w-tok dest=ws.t.test:443 decision=denied reason=no_credential"));
    assert!(lines[1].ends_with("principal=anonymous workload=- entry=w-tok dest=ws.t.test:443 decision=denied reason=invalid_token"));
    assert!(lines[2].ends_with("principal=user:alice workload=job-1 entry=w-tok dest=ws.t.test:443 decision=denied reason=not_admitted"));
    assert_eq!(r.store.reads(), 0);
}

#[tokio::test]
async fn ws_cluster_local_name_skips_deny_list_including_loopback() {
    let host = "svc.ns.svc.cluster.local";
    let r = rig(
        vec![ws_entry("w-cl", host, "header".into(), true)],
        MapResolver::with(host, &["127.0.0.1"]),
        false,
    );
    let t = token_for(&r, &["w-cl"]);
    let a = allow(run(&r, meta("/w-cl/chat", Some(&t))).await);
    assert_eq!(a.dial, vec!["127.0.0.1:443".parse().unwrap()]);
}

#[tokio::test]
async fn ws_denied_address_403() {
    let r = rig(
        vec![ws_entry("w-den", "ws.t.test", "header".into(), true)],
        MapResolver::with("ws.t.test", &["10.96.0.9"]),
        false,
    );
    let t = token_for(&r, &["w-den"]);
    let d = deny(run(&r, meta("/w-den/chat", Some(&t))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.body, DenyBody::Text("destination not allowed"));
    assert_eq!(d.reason, Reason::DenyList);
    assert!(
        audit_lines("w-den")[0].ends_with("dest=ws.t.test:443 decision=denied reason=deny_list")
    );
    assert_eq!(r.store.reads(), 0);
    assert_eq!(r.state.ws_concurrency.tracked_keys(), 0);
}

#[tokio::test]
async fn ws_dns_failure_and_ipv6_reasons() {
    let r = rig(
        vec![
            ws_entry("w-dns", "gone.t.test", "header".into(), true),
            ws_entry("w-v6", "v6.t.test", "header".into(), true),
        ],
        MapResolver::with("v6.t.test", &["2001:db8::1"]),
        false,
    );
    let t = token_for(&r, &["w-dns", "w-v6"]);
    let dns = deny(run(&r, meta("/w-dns/x", Some(&t))).await);
    assert_eq!(dns.reason, Reason::DnsFailed);
    let v6 = deny(run(&r, meta("/w-v6/x", Some(&t))).await);
    assert_eq!(v6.reason, Reason::NotIpv4);
}

#[tokio::test]
async fn ws_cap_8_per_entry_503_text() {
    let r = rig(
        vec![ws_entry("w-cap", "ws.t.test", "header".into(), true)],
        good(),
        false,
    );
    let t = token_for(&r, &["w-cap"]);
    let mut held = Vec::new();
    for _ in 0..MAX_TUNNELS_PER_ENTRY {
        held.push(allow(run(&r, meta("/w-cap/chat", Some(&t))).await));
    }
    let d = deny(run(&r, meta("/w-cap/chat", Some(&t))).await);
    assert_eq!(d.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        d.body,
        DenyBody::Text("too many open websocket pipes for this entry")
    );
    assert_eq!(d.reason, Reason::CapReached);
    assert!(audit_lines("w-cap")[0]
        .ends_with("dest=93.184.216.34:443 decision=denied reason=cap_reached"));
    // The cap is checked before the secret is read: the refused ninth never read it.
    assert_eq!(r.store.reads(), MAX_TUNNELS_PER_ENTRY);
    drop(held.pop());
    held.push(allow(run(&r, meta("/w-cap/chat", Some(&t))).await));
}

#[tokio::test]
async fn ws_header_and_query_stamp_after_cap() {
    let r = rig(
        vec![
            ws_entry("w-hdr", "ws.t.test", "header".into(), true),
            ws_entry(
                "w-qry",
                "ws.t.test",
                serde_json::json!({"type": "query", "param": "token"}),
                true,
            ),
        ],
        good(),
        false,
    );
    let t = token_for(&r, &["w-hdr", "w-qry"]);
    let h = allow(run(&r, meta("/w-hdr/chat?a=1", Some(&t))).await);
    assert_eq!(h.path_and_query, "/chat?a=1");
    assert_eq!(h.set_headers.len(), 1);
    assert_eq!(h.set_headers[0].0, header::AUTHORIZATION);
    assert_eq!(
        h.set_headers[0].1.to_str().unwrap(),
        format!("Bearer {SECRET}")
    );
    assert!(h.set_headers[0].1.is_sensitive());
    // The fixed names go; the handshake headers stay for the dialer to rebuild.
    let removed: Vec<&str> = h.remove_headers.iter().map(|n| n.as_str()).collect();
    assert_eq!(removed, ["host", "x-kubeclaw-token", "authorization"]);
    let sent = h.apply_headers(&meta("/w-hdr/chat", Some(&t)).headers);
    assert_eq!(
        sent.get(header::AUTHORIZATION).unwrap(),
        &format!("Bearer {SECRET}")
    );
    assert!(sent.contains_key("sec-websocket-key") && sent.contains_key("x-client"));
    assert!(!sent.contains_key("x-kubeclaw-token") && !sent.contains_key(header::HOST));
    let q = allow(run(&r, meta("/w-qry/chat?a=1", Some(&t))).await);
    assert!(q.set_headers.is_empty());
    assert!(
        q.path_and_query.starts_with("/chat?"),
        "{}",
        q.path_and_query
    );
    assert!(
        q.path_and_query.contains("a=1") && q.path_and_query.contains(&format!("token={SECRET}"))
    );
    assert!(!format!("{h:?}").contains(SECRET));
}

#[tokio::test]
async fn ws_permit_released_when_stamp_fails() {
    let r = rig(
        vec![ws_entry("w-fail", "ws.t.test", "header".into(), true)],
        good(),
        true,
    );
    let t = token_for(&r, &["w-fail"]);
    let d = deny(run(&r, meta("/w-fail/chat", Some(&t))).await);
    assert_eq!(d.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(d.reason, Reason::NoCredential);
    assert_eq!(r.store.reads(), 1);
    assert_eq!(r.state.ws_concurrency.tracked_keys(), 0);
    assert!(audit_lines("w-fail")[0]
        .ends_with("dest=93.184.216.34:443 decision=denied reason=no_credential"));
}

#[tokio::test]
async fn ws_cluster_host_header_and_dot_segments() {
    use super::super::Cluster;
    let mut plain = ws_entry("w-plain", "ws.t.test", "header".into(), true);
    plain["scheme"] = serde_json::json!("http");
    plain["port"] = serde_json::json!(80);
    let mut odd = ws_entry("w-odd", "ws.t.test", "header".into(), true);
    odd["port"] = serde_json::json!(8443);
    let r = rig(
        vec![
            ws_entry("w-tls", "ws.t.test", "header".into(), true),
            plain,
            odd,
        ],
        good(),
        false,
    );
    let t = token_for(&r, &["w-tls", "w-plain", "w-odd"]);
    for (target, cluster, host, path) in [
        ("/w-tls/a/./b", Cluster::Tls, "ws.t.test", "/a/b"),
        (
            "/w-plain/a/%2e/b?q=1",
            Cluster::Plain,
            "ws.t.test",
            "/a/b?q=1",
        ),
        ("/w-odd/chat", Cluster::Tls, "ws.t.test:8443", "/chat"),
    ] {
        let a = allow(run(&r, meta(target, Some(&t))).await);
        assert_eq!(Cluster::of(&a), cluster, "{target}");
        assert_eq!(a.host_header(), host, "{target}");
        assert_eq!(a.path_and_query, path, "{target}");
        // What the handler built before the verdict carried it: dial host plus the dialled port, default dropped.
        let scheme = if a.scheme == Scheme::Tls {
            crate::catalog::UpstreamScheme::Https
        } else {
            crate::catalog::UpstreamScheme::Http
        };
        assert_eq!(
            a.host_header(),
            crate::websocket::host_header_value(a.dial_host(), a.dial[0].port(), scheme)
        );
    }
}

#[tokio::test]
async fn ws_metrics_entry_matches_the_handlers_label() {
    let r = rig(
        vec![ws_entry("w-met", "ws.t.test", "header".into(), true)],
        good(),
        false,
    );
    let ctx = DecisionCtx::new(&r.state);
    for target in ["/w-met/chat", "/nothing/x", "/w-met/chat?k=1"] {
        let m = meta(target, None);
        let want = crate::proxy::entry_label(&r.state, target.split('?').next().unwrap());
        let v = super::super::decide(&ctx, m.clone()).await;
        assert_eq!(super::super::metrics_entry(&ctx, &m, &v), want, "{target}");
    }
}

#[tokio::test]
async fn ws_non_ascii_path_stays_as_received() {
    let r = rig(
        vec![ws_entry("w-raw", "ws.t.test", "header".into(), true)],
        good(),
        false,
    );
    let t = token_for(&r, &["w-raw"]);
    let a = allow(run(&r, meta("/w-raw/caf\u{e9}/%c3%a9?q=\u{e9}", Some(&t))).await);
    assert_eq!(a.path_and_query, "/caf\u{e9}/%c3%a9?q=\u{e9}");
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
async fn scope_websocket_handshake_is_path_matched() {
    let _s = serial().await;
    let r = rig(
        vec![ws_entry("w-sc", "ws.t.test", "header".into(), true)],
        good(),
        false,
    );
    let t = scoped_token(
        &r,
        &["w-sc"],
        serde_json::json!([{"host": "ws.t.test",
            "requests": {"allow": [{"methods": ["GET"], "path": "/chat/**"}]}}]),
    );
    let a = allow(run(&r, meta("/w-sc/chat/room", Some(&t))).await);
    assert_eq!(a.dial, vec!["93.184.216.34:443".parse().unwrap()]);
    // A path outside the rules is refused before the secret is read and before a slot is taken.
    let reads = r.store.reads();
    let d = deny(run(&r, meta("/w-sc/admin/api/secret-token-123?q=x", Some(&t))).await);
    assert_eq!(d.reason, Reason::PathNotAllowed);
    assert!(matches!(
        &d.body,
        DenyBody::Text("request not allowed by the task target scope")
    ));
    assert_eq!(r.store.reads(), reads);
    assert_eq!(
        r.state.ws_concurrency.tracked_keys(),
        1,
        "the refusal took no slot"
    );
    let lines = audit_lines("w-sc");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].ends_with(&format!(
        "reason=path_not_allowed scope_root={ROOT} layer=scope method=GET rule=allow-miss"
    )));
    assert!(!lines[0].contains("secret-token-123") && !lines[0].contains("q=x"));
    // Another host is out of scope.
    let other = scoped_token(&r, &["w-sc"], serde_json::json!([{"host": "else.test"}]));
    let d = deny(run(&r, meta("/w-sc/chat", Some(&other))).await);
    assert_eq!(d.reason, Reason::OutOfScope);
    // A CIDR target filters the one pinned address.
    let cidr = scoped_token(
        &r,
        &["w-sc"],
        serde_json::json!([{"cidr": "198.51.100.0/24"}]),
    );
    let d = deny(run(&r, meta("/w-sc/chat", Some(&cidr))).await);
    assert_eq!(d.reason, Reason::OutOfScope);
}

#[tokio::test]
async fn ws_dot_dot_is_refused_for_scope_rules_and_catalog_rules() {
    let _s = serial().await;
    let mut e = ws_entry("w-dd", "ws.t.test", "header".into(), true);
    e["requests"] = serde_json::json!({"deny": [{"methods": ["*"], "path": "/admin/**"}]});
    let r = rig(vec![e], good(), false);
    let scoped = scoped_token(
        &r,
        &["w-dd"],
        serde_json::json!([{"host": "ws.t.test",
            "requests": {"allow": [{"methods": ["GET"], "path": "/chat/**"}]}}]),
    );
    let plain = token_for(&r, &["w-dd"]);
    let reads = r.store.reads();
    for token in [&scoped, &plain] {
        for path in [
            "/w-dd/chat/../admin/x",
            "/w-dd/chat/%2e%2e/admin/x",
            "/w-dd/chat/%2E%2E/admin",
            "/w-dd/chat/..",
        ] {
            let d = deny(run(&r, meta(path, Some(token))).await);
            assert_eq!(d.status, StatusCode::BAD_REQUEST, "{path}");
            assert_eq!(d.reason, Reason::NotAdmitted, "{path}");
            assert!(matches!(
                &d.body,
                DenyBody::Text("path traversal is not allowed")
            ));
        }
    }
    assert_eq!(r.store.reads(), reads);
    // The clean path still decides by the rules.
    allow(run(&r, meta("/w-dd/chat/room", Some(&scoped))).await);
    let d = deny(run(&r, meta("/w-dd/admin/x", Some(&plain))).await);
    assert_eq!(d.reason, Reason::PathNotAllowed);
}
