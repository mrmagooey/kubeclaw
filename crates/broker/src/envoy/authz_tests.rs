//! Tests of the ext_authz adapter: request mapping, response mapping, refusals and the no-leak rules.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{HeaderName, HeaderValue, StatusCode};
use base64::Engine;
use tonic::Request;
use zeroize::Zeroizing;

use super::super::api::envoy::config::core::v3::{
    address::Address as AddrKind, socket_address::PortSpecifier, Address, HeaderMap as ProtoMap,
    HeaderValue as ProtoHv, SocketAddress,
};
use super::super::api::envoy::service::auth::v3::attribute_context::{
    HttpRequest, Peer, Request as AttrRequest,
};
use super::super::api::envoy::service::auth::v3::authorization_server::Authorization;
use super::super::api::envoy::service::auth::v3::check_response::HttpResponse;
use super::super::api::envoy::service::auth::v3::{
    AttributeContext, CheckRequest, CheckResponse, DeniedHttpResponse, OkHttpResponse,
};
use super::*;
use crate::catalog::{Catalog, CredentialId};
use crate::connect::{Resolver, TunnelConcurrency};
use crate::decision::{testkit, AuditCtx, CapKind, CapSlot, DynamicAudit, TimeoutClass};
use crate::secrets::{SecretError, SecretLocator, SecretStore, StoredSecret};
use crate::token::KeyRing;

const SECRET: &str = "sk-live-s3cr3t";
const QUERY_SECRET: &str = "qsecret-9d1f";

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

struct MapResolver(Mutex<HashMap<String, Vec<IpAddr>>>);

#[async_trait::async_trait]
impl Resolver for MapResolver {
    async fn lookup(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        self.0
            .lock()
            .unwrap()
            .get(host)
            .map(|ips| ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown host"))
    }
}

struct CountingStore(AtomicUsize);

#[async_trait::async_trait]
impl SecretStore for CountingStore {
    async fn get(&self, _r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        self.0.fetch_add(1, Ordering::SeqCst);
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

struct Rig {
    state: Arc<AppState>,
    ring: KeyRing,
    store: Arc<CountingStore>,
    book: Arc<SlotBook>,
    svc: AuthzService,
}

fn cred() -> serde_json::Value {
    serde_json::json!({"kind": "Secret", "name": "s", "key": "k"})
}

fn host_entry(
    id: &str,
    host: &str,
    port: u16,
    scheme: &str,
    position: serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "id": id, "host": host, "port": port, "scheme": scheme, "position": position,
        "base_url_envs": {}, "credential_ref": cred(),
    })
}

/// The log sink and the egress reporter every test that reads a line or an event needs.
fn init() {
    let _ = crate::proxy::LOG_LINES.get_or_init(Default::default);
    if crate::egress_report::installed().is_none() {
        crate::egress_report::install(crate::egress_report::Reporter::new(1024, 256));
    }
}

fn rig() -> Rig {
    rig_with(None)
}

/// [`rig`] with a real job gate instead of the harness bypass.
fn rig_with(gate: Option<crate::decision::JobGate>) -> Rig {
    init();
    let entries = vec![
        host_entry(
            "s-hdr",
            "api.test",
            443,
            "https",
            serde_json::json!("header"),
        ),
        host_entry(
            "s-plain",
            "plain.test",
            8080,
            "http",
            serde_json::json!("header"),
        ),
        host_entry(
            "s-query",
            "api.test",
            443,
            "https",
            serde_json::json!({"type": "query", "param": "key"}),
        ),
        host_entry(
            "s-body",
            "api.test",
            443,
            "https",
            serde_json::json!({"type": "body", "field": "f"}),
        ),
        host_entry(
            "s-json",
            "api.test",
            443,
            "https",
            serde_json::json!({"type": "json_body", "field": "f"}),
        ),
        host_entry(
            "s-basic",
            "api.test",
            443,
            "https",
            serde_json::json!({"type": "basic", "username_field": "u"}),
        ),
        serde_json::json!({"id": "t-db", "tunnel_host": "db.t.test", "tunnel_port": 5432}),
        {
            let mut e = host_entry(
                "w-ws",
                "ws.t.test",
                443,
                "https",
                serde_json::json!("header"),
            );
            e["websocket"] = serde_json::json!(true);
            e
        },
        serde_json::json!({"id": "p-pub", "public": {"hosts": ["api.pub.test"], "ports": [443], "allow_private_cidrs": []}}),
    ];
    let catalog = Catalog::from_json(&serde_json::json!({ "entries": entries })).unwrap();
    let ring = KeyRing::generate("k1");
    let store = Arc::new(CountingStore(AtomicUsize::new(0)));
    let mut answers: HashMap<String, Vec<IpAddr>> = HashMap::new();
    for host in [
        "api.test",
        "plain.test",
        "db.t.test",
        "ws.t.test",
        "api.pub.test",
    ] {
        answers.insert(host.to_string(), vec!["93.184.216.34".parse().unwrap()]);
    }
    let state = testkit::state_with_ranges(
        catalog.entries,
        &["10.96.0.0/12".parse().unwrap()],
        ring.clone(),
        Arc::new(MapResolver(Mutex::new(answers))),
        store.clone(),
    );
    let state = match gate {
        Some(gate) => testkit::with_gate(state, gate),
        None => state,
    };
    let book = Arc::new(SlotBook::new(Instant::now, Duration::from_secs(6)));
    let svc = AuthzService::new(state.clone(), book.clone());
    Rig {
        state,
        ring,
        store,
        book,
        svc,
    }
}

impl Rig {
    fn token(&self, sub: &str, creds: &[&str]) -> String {
        let creds: Vec<CredentialId> = creds
            .iter()
            .map(|c| CredentialId((*c).to_string()))
            .collect();
        self.ring
            .mint(
                "job-1",
                sub,
                &creds,
                Duration::from_secs(60),
                &crate::ScopeClaim::Unscoped,
            )
            .unwrap()
    }

    fn tunnel_token(&self, sub: &str, creds: &[&str]) -> String {
        let creds: Vec<CredentialId> = creds
            .iter()
            .map(|c| CredentialId((*c).to_string()))
            .collect();
        self.ring
            .mint_tunnel("job-1", sub, &creds, Duration::from_secs(60))
            .unwrap()
    }

    async fn check(&self, req: CheckRequest) -> CheckResponse {
        self.svc
            .check(Request::new(req))
            .await
            .unwrap()
            .into_inner()
    }
}

// ---------------------------------------------------------------------------
// CheckRequest and CheckResponse helpers
// ---------------------------------------------------------------------------

fn hv(k: &str, v: &[u8]) -> ProtoHv {
    ProtoHv {
        key: k.to_string(),
        value: String::new(),
        raw_value: v.to_vec(),
    }
}

fn check_req(method: &str, path: &str, authority: &str, headers: &[(&str, &[u8])]) -> CheckRequest {
    let mut list = vec![
        hv(":method", method.as_bytes()),
        hv(":authority", authority.as_bytes()),
    ];
    if !path.is_empty() || method != "CONNECT" {
        list.push(hv(":path", path.as_bytes()));
    }
    for (k, v) in headers {
        list.push(hv(k, v));
    }
    CheckRequest {
        attributes: Some(AttributeContext {
            source: Some(Peer {
                address: Some(Address {
                    address: Some(AddrKind::SocketAddress(SocketAddress {
                        address: "10.1.2.3".into(),
                        port_specifier: Some(PortSpecifier::PortValue(40000)),
                        ..Default::default()
                    })),
                }),
                ..Default::default()
            }),
            request: Some(AttrRequest {
                time: None,
                http: Some(HttpRequest {
                    method: method.to_string(),
                    path: path.to_string(),
                    host: authority.to_string(),
                    header_map: Some(ProtoMap { headers: list }),
                    ..Default::default()
                }),
            }),
            ..Default::default()
        }),
    }
}

fn get(path: &str, headers: &[(&str, &[u8])]) -> CheckRequest {
    check_req("GET", path, "broker.test", headers)
}

fn ok_of(r: &CheckResponse) -> &OkHttpResponse {
    match r.http_response.as_ref() {
        Some(HttpResponse::OkResponse(o)) => o,
        _ => panic!(
            "expected an OkResponse (status code {})",
            r.status.as_ref().unwrap().code
        ),
    }
}

fn denied_of(r: &CheckResponse) -> &DeniedHttpResponse {
    match r.http_response.as_ref() {
        Some(HttpResponse::DeniedResponse(d)) => d,
        _ => panic!("expected a DeniedResponse"),
    }
}

/// Header `(name, value, append_action)` triples of an OkResponse.
fn set_of(o: &OkHttpResponse) -> Vec<(String, String, i32)> {
    o.headers
        .iter()
        .map(|h| {
            let hv = h.header.as_ref().unwrap();
            (hv.key.clone(), hv.value.clone(), h.append_action)
        })
        .collect()
}

fn value_of(o: &OkHttpResponse, name: &str) -> Vec<String> {
    set_of(o)
        .into_iter()
        .filter(|(k, _, _)| k == name)
        .map(|(_, v, _)| v)
        .collect()
}

fn slot_of_response(r: &CheckResponse) -> SlotInfo {
    let fields = &r
        .dynamic_metadata
        .as_ref()
        .expect("dynamic metadata")
        .fields;
    let Some(prost_types::value::Kind::StringValue(s)) =
        fields.get(SLOT_FIELD).and_then(|v| v.kind.clone())
    else {
        panic!("no slot field");
    };
    SlotInfo::decode(&s).expect("slot decodes")
}

fn deny_status(r: &CheckResponse) -> (u16, String) {
    assert_eq!(r.status.as_ref().unwrap().code, 7);
    let d = denied_of(r);
    (
        u16::try_from(d.status.as_ref().unwrap().code).unwrap(),
        d.body.clone(),
    )
}

fn denied_header(d: &DeniedHttpResponse, name: &str) -> Option<String> {
    d.headers
        .iter()
        .filter_map(|h| h.header.as_ref())
        .find(|h| h.key == name)
        .map(|h| h.value.clone())
}

fn audit_lines(needle: &str) -> Vec<String> {
    crate::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains(needle))
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// to_request_meta
// ---------------------------------------------------------------------------

#[test]
fn check_request_to_meta_table() {
    // Path with query: the target keeps the query; headers are lower-cased; pseudo-headers are not headers; Host is
    // restored from `:authority`; the body is never present; the peer comes from the source address.
    let m = to_request_meta(&get(
        "/e/x?a=1&b=2",
        &[("X-Client", b"keep"), ("x-kubeclaw-token", b"tok")],
    ))
    .unwrap();
    assert_eq!(
        (m.mode, m.method.as_str(), m.target.as_str()),
        (Mode::Path, "GET", "/e/x?a=1&b=2")
    );
    assert_eq!(m.headers.get("x-client").unwrap(), "keep");
    assert_eq!(m.headers.get("host").unwrap(), "broker.test");
    assert!(m.headers.keys().all(|k| !k.as_str().starts_with(':')));
    assert!(m.body.is_none());
    assert_eq!(m.peer, Some("10.1.2.3:40000".parse().unwrap()));

    // CONNECT: the authority is the target, proxy-authorization is carried.
    let m = to_request_meta(&check_req(
        "CONNECT",
        "",
        "db.t.test:5432",
        &[("proxy-authorization", b"Basic Zm9v")],
    ))
    .unwrap();
    assert_eq!(
        (m.mode, m.target.as_str()),
        (Mode::Connect, "db.t.test:5432")
    );
    assert_eq!(m.headers.get("proxy-authorization").unwrap(), "Basic Zm9v");

    // WebSocket handshake.
    let ws = [
        ("upgrade", b"websocket".as_slice()),
        ("connection", b"Upgrade"),
        ("sec-websocket-version", b"13"),
        ("sec-websocket-key", b"k"),
    ];
    let m = to_request_meta(&get("/w-ws/chat", &ws)).unwrap();
    assert_eq!(m.mode, Mode::WebSocket);
    // A POST with the same headers is an ordinary path request.
    let m = to_request_meta(&check_req("POST", "/w-ws/chat", "broker.test", &ws)).unwrap();
    assert_eq!(m.mode, Mode::Path);

    // Absolute-form target: the Rust handlers read the path of the `Uri`.
    let m = to_request_meta(&get("http://evil.test/e/x?a=1", &[])).unwrap();
    assert_eq!(m.target, "/e/x?a=1");

    // A target without a leading slash that `Uri` takes as an authority has no path: the Rust plane routes "" (404).
    assert_eq!(to_request_meta(&get("noslash", &[])).unwrap().target, "");
    assert_eq!(to_request_meta(&get("*", &[])).unwrap().target, "*");

    // `%00` is not decoded and not refused (the Rust plane forwards it).
    let m = to_request_meta(&get("/e/x%00y", &[])).unwrap();
    assert_eq!(m.target, "/e/x%00y");

    // Duplicates stay apart, in order (the first wins, as on the Rust plane).
    let m = to_request_meta(&get(
        "/e",
        &[
            ("x-kubeclaw-token", b"first"),
            ("x-kubeclaw-token", b"second"),
        ],
    ))
    .unwrap();
    let all: Vec<_> = m.headers.get_all("x-kubeclaw-token").iter().collect();
    assert_eq!(all, vec!["first", "second"]);

    // A non-UTF-8 value is carried as bytes (no panic); the token reader then refuses it as missing.
    let m = to_request_meta(&get("/e", &[("x-kubeclaw-token", b"\xff\xfe")])).unwrap();
    assert_eq!(
        m.headers.get("x-kubeclaw-token").unwrap().as_bytes(),
        b"\xff\xfe"
    );

    // Without `header_map` the joined `headers` map is used.
    let mut req = get("/e", &[]);
    let http = req
        .attributes
        .as_mut()
        .unwrap()
        .request
        .as_mut()
        .unwrap()
        .http
        .as_mut()
        .unwrap();
    http.header_map = None;
    http.headers.insert("x-only".into(), "joined".into());
    assert_eq!(
        to_request_meta(&req)
            .unwrap()
            .headers
            .get("x-only")
            .unwrap(),
        "joined"
    );
}

#[test]
fn refused_requests_get_the_ingress_answer() {
    let refuse = |req: CheckRequest| {
        let d = to_request_meta(&req).expect_err("refused");
        assert_eq!(
            (d.status, &d.body),
            (StatusCode::BAD_REQUEST, &DenyBody::Empty)
        );
    };
    // An empty :path on a non-CONNECT: hyper answers 400, empty body, on a request line with no target.
    refuse(get("", &[]));
    refuse(get("/e/x y", &[]));
    refuse(get("/e/x\"y?a=<", &[]));
    refuse(get("/e/x\x01y", &[]));
    refuse(get("/e/x?a=\"b", &[]));
    refuse(check_req("CONNECT", "", "no-port", &[]));
    refuse(check_req("CONNECT", "", "a b:443", &[]));
    refuse(check_req("CONNECT", "", "host:99999", &[]));
    // A header value hyper would never deliver.
    refuse(get("/e", &[("x-bad", b"a\nb")]));
    refuse(get("/e", &[("bad name", b"v")]));
    // No HTTP part at all.
    let none = CheckRequest::default();
    assert!(to_request_meta(&none).is_err());
}

/// The bytes the Rust plane's ingress answers 400 for, per position, measured for every byte value against the
/// Rust plane by `conformance/egress/tests/rust_plane_targets.rs` (400 with an empty body). Pinned here too.
fn measured_refused(position: &str, b: u8) -> bool {
    let ctl_space_high = b <= 0x20 || b == 0x7f || b >= 0x80;
    match position {
        "path" | "pathend" => ctl_space_high || b == b'<' || b == b'>' || b == b'`',
        "query" => ctl_space_high || b == b'"' || b == b'<' || b == b'>',
        _ => unreachable!(),
    }
}

#[test]
fn ingress_refusal_matches_the_measured_rust_plane_for_every_byte() {
    for b in 0u8..=255 {
        for (position, target) in [
            ("path", [b"/e/x".as_slice(), &[b], b"y"].concat()),
            ("query", [b"/e/x?a=".as_slice(), &[b], b"y"].concat()),
            ("pathend", [b"/e/x".as_slice(), &[b]].concat()),
        ] {
            assert_eq!(
                ingress_refuses(&target),
                measured_refused(position, b),
                "{position} {b:#04x}"
            );
        }
    }
    assert!(ingress_refuses(b""));
    assert!(!ingress_refuses(b"/e/x#frag"));
}

#[tokio::test]
async fn comma_joined_token_is_an_invalid_token_not_the_first_value() {
    let r = rig();
    let t = r.token("user:alice", &["s-hdr"]);
    let resp = r
        .check(get(
            "/s-hdr/x",
            &[("x-kubeclaw-token", format!("{t}, junk").as_bytes())],
        ))
        .await;
    assert_eq!(deny_status(&resp), (401, "invalid token".to_string()));
    let resp = r
        .check(get("/s-hdr/x", &[("x-kubeclaw-token", t.as_bytes())]))
        .await;
    ok_of(&resp);
    // Two headers: the first one counts (the Rust plane's `headers.get`).
    let resp = r
        .check(get(
            "/s-hdr/x",
            &[
                ("x-kubeclaw-token", b"junk"),
                ("x-kubeclaw-token", t.as_bytes()),
            ],
        ))
        .await;
    assert_eq!(deny_status(&resp).0, 401);
    // A non-UTF-8 token value is a missing token.
    let resp = r
        .check(get("/s-hdr/x", &[("x-kubeclaw-token", b"\xff")]))
        .await;
    assert_eq!(
        deny_status(&resp),
        (401, "missing capability token".to_string())
    );
}

// ---------------------------------------------------------------------------
// Verdict -> response, one row per mode
// ---------------------------------------------------------------------------

fn basic_value(token: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("kubeclaw:{token}"))
    )
}

#[tokio::test]
async fn verdict_to_response_table() {
    let r = rig();
    let t = r.token(
        "user:alice",
        &["s-hdr", "s-plain", "s-query", "w-ws", "p-pub"],
    );
    let tt = r.tunnel_token("user:alice", &["t-db"]);
    let client = [
        ("x-client", b"keep".as_slice()),
        ("authorization", b"Bearer client-own"),
        ("proxy-authorization", b"Basic zzz"),
    ];
    let with = |extra: &[(&'static str, Vec<u8>)]| -> Vec<(&str, Vec<u8>)> {
        let mut v: Vec<(&str, Vec<u8>)> = client.iter().map(|(k, v)| (*k, v.to_vec())).collect();
        v.extend(extra.iter().cloned());
        v
    };
    let hdrs = |v: &Vec<(&str, Vec<u8>)>| -> Vec<(String, Vec<u8>)> {
        v.iter()
            .map(|(k, b)| ((*k).to_string(), b.clone()))
            .collect()
    };
    let send = |method: &str, path: &str, authority: &str, v: Vec<(&str, Vec<u8>)>| {
        let owned = hdrs(&v);
        let refs: Vec<(&str, &[u8])> = owned
            .iter()
            .map(|(k, b)| (k.as_str(), b.as_slice()))
            .collect();
        r.check(check_req(method, path, authority, &refs))
    };

    // Static, https, header position: the stamped Authorization appears once and replaces the client's.
    let resp = send(
        "GET",
        "/s-hdr/v1/x?a=1",
        "broker.test",
        with(&[("x-kubeclaw-token", t.clone().into_bytes())]),
    )
    .await;
    let o = ok_of(&resp);
    assert_eq!(value_of(o, ":path"), ["/v1/x?a=1"]);
    assert_eq!(value_of(o, ":authority"), ["api.test"]);
    assert_eq!(
        value_of(o, "x-envoy-original-dst-host"),
        ["93.184.216.34:443"]
    );
    assert_eq!(value_of(o, "x-kubeclaw-cluster"), ["tls"]);
    assert_eq!(value_of(o, "authorization"), [format!("Bearer {SECRET}")]);
    assert!(
        o.headers.iter().all(|h| h.append_action == 2),
        "every header overwrites"
    );
    assert!(o.headers_to_remove.iter().any(|n| n == "x-kubeclaw-token"));
    // The static route forwards Proxy-Authorization, as the Rust plane does (only public strips it).
    assert!(!o
        .headers_to_remove
        .iter()
        .any(|n| n == "proxy-authorization"));
    assert!(
        !o.headers_to_remove.iter().any(|n| n == "authorization"),
        "set, so not removed"
    );
    assert!(
        !o.headers_to_remove.iter().any(|n| n == "host"),
        "host is :authority"
    );
    assert!(o
        .headers
        .iter()
        .all(|h| h.header.as_ref().unwrap().key != "x-kubeclaw-slot"));
    assert_eq!(resp.status.as_ref().unwrap().code, 0);
    assert!(o.response_headers_to_add.is_empty() && o.query_parameters_to_set.is_empty());
    let slot = slot_of_response(&resp);
    assert_eq!(
        (
            slot.entry.as_str(),
            slot.principal.as_str(),
            slot.workload.as_str()
        ),
        ("s-hdr", "user:alice", "job-1")
    );
    assert_eq!((slot.route, slot.kind), (Route::Static, None));

    // Static, plain http.
    let resp = send(
        "GET",
        "/s-plain/p",
        "broker.test",
        with(&[("x-kubeclaw-token", t.clone().into_bytes())]),
    )
    .await;
    let o = ok_of(&resp);
    assert_eq!(value_of(o, "x-kubeclaw-cluster"), ["plain"]);
    assert_eq!(value_of(o, ":authority"), ["plain.test:8080"]);
    assert_eq!(
        value_of(o, "x-envoy-original-dst-host"),
        ["93.184.216.34:8080"]
    );

    // Query position: the credential travels in :path, no query_parameters_to_set.
    let resp = send(
        "GET",
        "/s-query/p?a=1&key=evil",
        "broker.test",
        with(&[("x-kubeclaw-token", t.clone().into_bytes())]),
    )
    .await;
    let o = ok_of(&resp);
    let path = value_of(o, ":path");
    assert!(
        path[0].contains(&format!("key={SECRET}")) && !path[0].contains("evil"),
        "{path:?}"
    );
    assert!(o.query_parameters_to_set.is_empty() && o.query_parameters_to_remove.is_empty());

    // Public path route.
    let resp = send(
        "GET",
        "/p-pub/api.pub.test/v1/x",
        "broker.test",
        with(&[("x-kubeclaw-token", t.clone().into_bytes())]),
    )
    .await;
    let o = ok_of(&resp);
    assert_eq!(value_of(o, "x-kubeclaw-cluster"), ["tls_public"]);
    assert_eq!(value_of(o, ":authority"), ["api.pub.test"]);
    assert_eq!(slot_of_response(&resp).route, Route::Public);
    for gone in [
        "x-kubeclaw-token",
        "authorization",
        "proxy-authorization",
        "host",
    ] {
        let there = o.headers_to_remove.iter().any(|n| n == gone);
        assert_eq!(there, gone != "host", "{gone}: {:?}", o.headers_to_remove);
    }

    // Tunnel CONNECT: no :path, no :authority, a slot with a cap.
    let resp = send(
        "CONNECT",
        "",
        "db.t.test:5432",
        vec![("x-kubeclaw-token", tt.clone().into_bytes())],
    )
    .await;
    let o = ok_of(&resp);
    assert_eq!(value_of(o, "x-kubeclaw-cluster"), ["tcp"]);
    assert_eq!(
        value_of(o, "x-envoy-original-dst-host"),
        ["93.184.216.34:5432"]
    );
    assert!(value_of(o, ":authority").is_empty() && value_of(o, ":path").is_empty());
    let slot = slot_of_response(&resp);
    assert_eq!(
        (slot.entry.as_str(), slot.route, slot.kind),
        ("t-db", Route::Tunnel, Some(CapKind::Tunnel))
    );
    assert_eq!(slot.principal, "user:alice");
    assert_eq!(r.book.open_count(), 1);

    // Public CONNECT: tcp_public, the cap key is entry + principal.
    let resp = send(
        "CONNECT",
        "",
        "api.pub.test:443",
        vec![("proxy-authorization", basic_value(&t).into_bytes())],
    )
    .await;
    let o = ok_of(&resp);
    assert_eq!(value_of(o, "x-kubeclaw-cluster"), ["tcp_public"]);
    assert!(value_of(o, ":authority").is_empty());
    let slot = slot_of_response(&resp);
    assert_eq!(
        (slot.route, slot.kind),
        (Route::PublicConnect, Some(CapKind::PublicConnect))
    );
    assert_eq!(slot.key, "p-pub\nuser:alice");
    assert_eq!(r.book.open_count(), 2);

    // WebSocket.
    let ws = vec![
        ("upgrade", b"websocket".to_vec()),
        ("connection", b"Upgrade".to_vec()),
        ("sec-websocket-version", b"13".to_vec()),
        ("sec-websocket-key", b"k".to_vec()),
        ("x-kubeclaw-token", t.clone().into_bytes()),
    ];
    let resp = send("GET", "/w-ws/chat", "broker.test", ws).await;
    let o = ok_of(&resp);
    assert_eq!(value_of(o, "x-kubeclaw-cluster"), ["tls"]);
    assert_eq!(value_of(o, ":authority"), ["ws.t.test"]);
    assert_eq!(slot_of_response(&resp).kind, Some(CapKind::WebSocket));
    assert_eq!(r.book.open_count(), 3);
}

fn base_allow() -> Allow {
    Allow {
        route: Route::Static,
        entry_id: "e".into(),
        actor: Some(Actor {
            principal: "p".into(),
            workload: "w".into(),
            turn: "t1".into(),
            scope_root: String::new(),
        }),
        dial: vec!["93.184.216.34:443".parse().unwrap()],
        scheme: Scheme::Tls,
        authority: "example.test:443".into(),
        path_and_query: "/x".into(),
        set_headers: vec![],
        remove_headers: vec![],
        body: None,
        needs_body: false,
        job: None,
        cap: None,
        timeout: TimeoutClass::None,
        audit: AuditCtx {
            who: None,
            entry_label: "e".into(),
            dest: "example.test:443".into(),
            kind: "static".into(),
            dynamic: None,
        },
    }
}

fn new_book() -> SlotBook {
    SlotBook::new(Instant::now, Duration::from_secs(6))
}

#[test]
fn set_headers_overwrite_once_then_append_and_removals_skip_set_names() {
    let mut a = base_allow();
    a.set_headers = vec![
        (
            HeaderName::from_static("authorization"),
            HeaderValue::from_static("Bearer one"),
        ),
        (
            HeaderName::from_static("x-multi"),
            HeaderValue::from_static("a"),
        ),
        (
            HeaderName::from_static("x-multi"),
            HeaderValue::from_static("b"),
        ),
    ];
    a.remove_headers = vec![
        axum::http::header::HOST,
        HeaderName::from_static("x-kubeclaw-token"),
        HeaderName::from_static("authorization"),
        HeaderName::from_static("x-multi"),
    ];
    let resp = to_check_response(Verdict::Allow(Box::new(a)), &new_book());
    let o = ok_of(&resp);
    let multi: Vec<_> = set_of(o)
        .into_iter()
        .filter(|(k, _, _)| k == "x-multi")
        .collect();
    assert_eq!(
        multi,
        vec![
            ("x-multi".into(), "a".into(), 2),
            ("x-multi".into(), "b".into(), 0)
        ]
    );
    assert_eq!(o.headers_to_remove, ["x-kubeclaw-token"]);
}

#[test]
fn deny_table() {
    let book = new_book();
    let cases: Vec<(Deny, u16, &str, Option<&str>)> = vec![
        (
            Deny::text(
                StatusCode::UNAUTHORIZED,
                "invalid token",
                Reason::InvalidToken,
            ),
            401,
            "invalid token",
            Some("text/plain; charset=utf-8"),
        ),
        (
            Deny::text(
                StatusCode::FORBIDDEN,
                "credential not authorized",
                Reason::NotAdmitted,
            ),
            403,
            "credential not authorized",
            Some("text/plain; charset=utf-8"),
        ),
        (
            Deny::text(
                StatusCode::FORBIDDEN,
                "destination not allowed",
                Reason::DenyList,
            ),
            403,
            "destination not allowed",
            None,
        ),
        (
            Deny::text(
                StatusCode::FORBIDDEN,
                "service not authorized",
                Reason::NotAdmitted,
            ),
            403,
            "service not authorized",
            None,
        ),
        (
            Deny::text(
                StatusCode::NOT_FOUND,
                "no catalog entry for this path",
                Reason::NotAdmitted,
            ),
            404,
            "no catalog entry for this path",
            None,
        ),
        (
            Deny::empty(StatusCode::FORBIDDEN, Reason::NotAdmitted),
            403,
            "",
            None,
        ),
    ];
    for (deny, status, body, content_type) in cases {
        let resp = to_check_response(Verdict::Deny(deny), &book);
        assert_eq!(deny_status(&resp), (status, body.to_string()));
        if let Some(ct) = content_type {
            assert_eq!(
                denied_header(denied_of(&resp), "content-type").as_deref(),
                Some(ct)
            );
        }
        if body.is_empty() {
            assert!(
                denied_of(&resp).headers.is_empty(),
                "an empty-body refusal has no content-type"
            );
        }
    }
    // 413 coded: the exact JSON of `proxy::coded_refusal`.
    let resp = to_check_response(
        Verdict::Deny(Deny::coded(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_big",
            "request too large",
            "detail",
            Reason::NotAdmitted,
        )),
        &book,
    );
    let (status, body) = deny_status(&resp);
    assert_eq!(status, 413);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({"error": "request too large", "code": "too_big"})
    );
    assert_eq!(
        denied_header(denied_of(&resp), "content-type").as_deref(),
        Some("application/json")
    );
    // 407 keeps its challenge.
    let mut d = Deny::empty(
        StatusCode::PROXY_AUTHENTICATION_REQUIRED,
        Reason::NoCredential,
    );
    d.headers.push((
        axum::http::header::PROXY_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"kubeclaw\""),
    ));
    let resp = to_check_response(Verdict::Deny(d), &book);
    assert_eq!(deny_status(&resp), (407, String::new()));
    assert_eq!(
        denied_header(denied_of(&resp), "proxy-authenticate").as_deref(),
        Some("Basic realm=\"kubeclaw\"")
    );
}

#[tokio::test]
async fn real_decision_denies_keep_their_bodies_and_connect_denies_are_empty() {
    let r = rig();
    let t = r.token("user:alice", &["s-hdr"]);
    let resp = r.check(get("/s-hdr/x", &[])).await;
    assert_eq!(deny_status(&resp), (401, "missing capability token".into()));
    let resp = r
        .check(get("/nope/x", &[("x-kubeclaw-token", t.as_bytes())]))
        .await;
    assert_eq!(
        deny_status(&resp),
        (404, "no catalog entry for this path".into())
    );
    let resp = r
        .check(check_req("CONNECT", "", "db.t.test:5432", &[]))
        .await;
    let (status, body) = deny_status(&resp);
    assert_eq!((status, body.as_str()), (401, ""));
    let resp = r
        .check(check_req("CONNECT", "", "api.pub.test:443", &[]))
        .await;
    assert_eq!(deny_status(&resp), (407, String::new()));
    assert_eq!(
        denied_header(denied_of(&resp), "proxy-authenticate").as_deref(),
        Some("Basic realm=\"kubeclaw\"")
    );
}

// ---------------------------------------------------------------------------
// D4: body positions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn body_position_denied_before_secret_read() {
    let r = rig();
    let reporter = crate::egress_report::installed().unwrap().clone();
    for id in ["s-body", "s-json", "s-basic"] {
        let t = r.token(&format!("user:{id}"), &[id]);
        let resp = r
            .check(get(
                &format!("/{id}/x"),
                &[("x-kubeclaw-token", t.as_bytes())],
            ))
            .await;
        assert_eq!(
            deny_status(&resp),
            (403, UNSUPPORTED_POSITION_BODY.to_string()),
            "{id}"
        );
        assert_eq!(
            UNSUPPORTED_POSITION_BODY,
            "credential position not supported by this data plane"
        );
        // The audit line, end to end.
        let lines = audit_lines(&format!("principal=user:{id} "));
        let lines: Vec<_> = lines
            .iter()
            .filter(|l| l.contains(&format!("entry={id} ")))
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with("kubeclaw-broker: audit ")
                && lines[0].ends_with("decision=denied reason=unsupported_position"),
            "{}",
            lines[0]
        );
        assert!(lines[0].contains("dest=api.test:443"), "{}", lines[0]);
        // The egress event, end to end.
        let events: Vec<_> = reporter
            .snapshot()
            .into_iter()
            .filter(|e| {
                e.entry == id && e.principal.as_deref() == Some(format!("user:{id}").as_str())
            })
            .collect();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(
            (
                events[0].reason,
                events[0].dest.as_str(),
                events[0].principal.as_deref()
            ),
            (
                "unsupported_position",
                "api.test:443",
                Some(&*format!("user:{id}"))
            )
        );
        assert_eq!(events[0].workload.as_deref(), Some("job-1"));
    }
    assert_eq!(r.store.0.load(Ordering::SeqCst), 0, "no secret was read");
    assert_eq!(r.book.open_count(), 0);
    assert_eq!(r.state.tunnel_concurrency.tracked_keys(), 0);
    // A request with no token is still refused for the token, not for the position.
    let resp = r.check(get("/s-body/x", &[])).await;
    assert_eq!(deny_status(&resp).0, 401);
}

#[test]
fn dynamic_body_position_audits_under_the_service_identity() {
    init();
    let svc = uuid::Uuid::new_v4();
    let mut a = base_allow();
    a.route = Route::Dynamic;
    a.entry_id = format!("svc:{svc}");
    a.needs_body = true;
    a.dial = vec![];
    a.audit.dest = "dyn-unsupported.test:443".into();
    a.audit.dynamic = Some(DynamicAudit {
        svc,
        owner: None,
        pri: "pri-x".into(),
    });
    let resp = to_check_response(Verdict::Allow(Box::new(a)), &new_book());
    assert_eq!(
        deny_status(&resp),
        (403, UNSUPPORTED_POSITION_BODY.to_string())
    );
    let lines = audit_lines("dyn-unsupported.test:443");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains(&svc.to_string())
            && lines[0].contains("decision=denied reason=unsupported_position"),
        "{}",
        lines[0]
    );
    let events: Vec<_> = crate::egress_report::installed()
        .unwrap()
        .snapshot()
        .into_iter()
        .filter(|e| e.dest == "dyn-unsupported.test:443")
        .collect();
    assert_eq!(
        (events.len(), events[0].reason),
        (1, "unsupported_position")
    );
}

// ---------------------------------------------------------------------------
// Permits and internal refusals
// ---------------------------------------------------------------------------

fn capped_allow(conc: &Arc<TunnelConcurrency>, key: &str) -> Allow {
    let mut a = base_allow();
    a.route = Route::Tunnel;
    a.scheme = Scheme::Tcp;
    a.cap = Some(CapSlot {
        kind: CapKind::Tunnel,
        key: key.into(),
        permit: TunnelConcurrency::try_acquire(conc, key).expect("a slot"),
    });
    a
}

#[test]
fn capped_allow_moves_permit_to_book() {
    let conc = Arc::new(TunnelConcurrency::default());
    let book = new_book();
    let a = capped_allow(&conc, "e");
    let resp = to_check_response(Verdict::Allow(Box::new(a)), &book);
    let slot = slot_of_response(&resp);
    assert_eq!((slot.kind, slot.key.as_str()), (Some(CapKind::Tunnel), "e"));
    assert_eq!(conc.tracked_keys(), 1, "the permit is alive");
    assert_eq!(book.open_count(), 1);
    assert!(book.release(&slot.id));
    assert_eq!(conc.tracked_keys(), 0, "released with the slot");
}

#[test]
fn deny_after_cap_drops_permit() {
    let conc = Arc::new(TunnelConcurrency::default());
    let book = new_book();
    // An Allow the adapter refuses (nothing to dial) must give its permit back and take no slot.
    let mut a = capped_allow(&conc, "e");
    a.dial = vec![];
    let resp = to_check_response(Verdict::Allow(Box::new(a)), &book);
    assert_eq!(deny_status(&resp), (500, UPSTREAM_FAILED_BODY.to_string()));
    assert_eq!(conc.tracked_keys(), 0);
    assert_eq!(book.open_count(), 0);
    // A plain Deny dropping nothing is fine too; a body-needing Allow with a permit also returns it.
    let mut a = capped_allow(&conc, "e2");
    a.needs_body = true;
    let resp = to_check_response(Verdict::Allow(Box::new(a)), &book);
    assert_eq!(deny_status(&resp).0, 403);
    assert_eq!(conc.tracked_keys(), 0);
}

#[test]
fn a_slot_too_large_for_the_metadata_fails_closed_and_returns_the_permit() {
    let conc = Arc::new(TunnelConcurrency::default());
    let book = new_book();
    let mut a = capped_allow(&conc, "e");
    a.entry_id = "x".repeat(3000);
    let resp = to_check_response(Verdict::Allow(Box::new(a)), &book);
    assert_eq!(deny_status(&resp).0, 503);
    assert!(resp.dynamic_metadata.is_none());
    assert_eq!(conc.tracked_keys(), 0, "the permit went back");
    assert_eq!(book.open_count(), 0);
    // Without a cap there is nothing to count, but the audit would still be lost: refused too.
    let mut a = base_allow();
    a.entry_id = "x".repeat(3000);
    let resp = to_check_response(Verdict::Allow(Box::new(a)), &book);
    assert_eq!(
        deny_status(&resp),
        (500, "upstream request failed".to_string())
    );
}

#[test]
fn a_routing_value_that_is_not_a_header_value_fails_closed() {
    let conc = Arc::new(TunnelConcurrency::default());
    let book = new_book();
    let mut a = capped_allow(&conc, "e");
    a.scheme = Scheme::Tls;
    a.path_and_query = "/x\u{1}y".into();
    let resp = to_check_response(Verdict::Allow(Box::new(a)), &book);
    assert_eq!(
        deny_status(&resp),
        (500, "upstream request failed".to_string())
    );
    assert!(resp.dynamic_metadata.is_none());
    assert_eq!((book.open_count(), conc.tracked_keys()), (0, 0));
}

#[test]
fn empty_dial_without_needs_body_is_a_500_never_a_dial() {
    let mut a = base_allow();
    a.dial = vec![];
    let resp = to_check_response(Verdict::Allow(Box::new(a)), &new_book());
    assert_eq!(
        deny_status(&resp),
        (500, "upstream request failed".to_string())
    );
    assert!(resp.dynamic_metadata.is_none());
}

#[test]
fn an_unparsable_static_url_is_denied_like_the_rust_plane_with_an_error_audit() {
    // The decision hands the raw path back when the URL does not parse; the Rust plane's send then fails: 502,
    // an `error` audit line with reason upstream_error.
    init();
    let mut a = base_allow();
    a.authority = "bad host.test:443".into();
    a.audit.dest = "bad host.test:443".into();
    a.entry_id = "s-raw".into();
    a.path_and_query = "/raw?k=1".into();
    let resp = to_check_response(Verdict::Allow(Box::new(a)), &new_book());
    assert_eq!(
        deny_status(&resp),
        (502, "upstream request failed".to_string())
    );
    let lines = audit_lines("entry=s-raw ");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].ends_with("decision=error reason=upstream_error"),
        "{}",
        lines[0]
    );
    // The same Allow with a parsable host is sent.
    let mut ok = base_allow();
    ok.entry_id = "s-fine".into();
    assert!(matches!(
        to_check_response(Verdict::Allow(Box::new(ok)), &new_book()).http_response,
        Some(HttpResponse::OkResponse(_))
    ));
}

// ---------------------------------------------------------------------------
// No leaks
// ---------------------------------------------------------------------------

#[test]
fn no_debug_of_responses() {
    let source = include_str!("authz.rs");
    for banned in [
        "{:?}",
        "{:#?}",
        "dbg!",
        "println!",
        "eprintln!",
        "tracing::",
        "log::",
    ] {
        assert!(
            !source.contains(banned),
            "authz.rs must not contain {banned}"
        );
    }
    // No `Debug` of a CheckRequest, headers or a path either: nothing in the file formats a request.
    assert!(
        !source.contains("format!(\"{req") && !source.contains("{path"),
        "no request text in a format string"
    );
}

#[tokio::test]
async fn a_query_stamped_secret_is_never_logged_or_debugged() {
    let r = rig();
    let t = r.token("user:qs", &["s-query", "s-body"]);
    let q = format!("a=1&key={QUERY_SECRET}");
    // Allowed (the secret is stamped into :path, which Envoy carries) and denied variants.
    let resp = r
        .check(get(
            &format!("/s-query/p?{q}"),
            &[("x-kubeclaw-token", t.as_bytes())],
        ))
        .await;
    ok_of(&resp);
    r.check(get(
        &format!("/s-body/p?{q}"),
        &[("x-kubeclaw-token", t.as_bytes())],
    ))
    .await;
    r.check(get(
        &format!("/nope/p?{q}"),
        &[("x-kubeclaw-token", t.as_bytes())],
    ))
    .await;
    r.check(get(
        &format!("/s-query/p?{q}\u{1}"),
        &[("x-kubeclaw-token", t.as_bytes())],
    ))
    .await;
    let meta = to_request_meta(&get(
        &format!("/s-query/p?{q}"),
        &[("x-kubeclaw-token", t.as_bytes())],
    ))
    .unwrap();
    assert!(!format!("{meta:?}").contains(QUERY_SECRET));
    assert!(!format!("{meta:?}").contains("/p?a=1"));
    for line in crate::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
    {
        assert!(
            !line.contains(QUERY_SECRET) && !line.contains(SECRET),
            "{line}"
        );
    }
    for event in crate::egress_report::installed().unwrap().snapshot() {
        assert!(!format!("{event:?}").contains(QUERY_SECRET));
    }
}

#[test]
fn the_raw_path_bytes_are_parsed_not_a_lossy_string() {
    let m = to_request_meta(&get("/e/caf\u{e9}", &[])).unwrap();
    assert_eq!(m.target, "/e/caf\u{e9}");
}

const WS_HANDSHAKE: [(&str, &[u8]); 4] = [
    ("upgrade", b"websocket"),
    ("connection", b"upgrade"),
    ("sec-websocket-version", b"13"),
    ("sec-websocket-key", b"k"),
];

/// C10 (M3): the Rust plane refuses a WebSocket handshake that carries a body (`content-length` above 0 or any
/// `transfer-encoding`) with 400 before it decides anything; the adapter answers the same, whatever the size.
#[tokio::test]
async fn websocket_handshake_with_a_body_is_a_400_like_the_rust_plane() {
    let r = rig();
    let t = r.token("user:alice", &["s-hdr"]);
    let with = |extra: (&'static str, &'static [u8])| {
        let mut h: Vec<(&str, &[u8])> = WS_HANDSHAKE.to_vec();
        h.push(extra);
        h
    };
    for extra in [
        ("content-length", &b"5"[..]),
        ("content-length", &b"9437184"[..]),
        ("transfer-encoding", &b"chunked"[..]),
    ] {
        let mut headers = with(extra);
        headers.push(("x-kubeclaw-token", t.as_bytes()));
        let resp = r.check(get("/s-hdr/chat", &headers)).await;
        assert_eq!(
            deny_status(&resp),
            (400, "websocket handshake must not carry a body".to_string()),
            "{extra:?}"
        );
    }
    // No body: the decision answers (this entry is not a websocket entry).
    let mut headers = with(("content-length", &b"0"[..]));
    headers.push(("x-kubeclaw-token", t.as_bytes()));
    let resp = r.check(get("/s-hdr/chat", &headers)).await;
    assert_eq!(deny_status(&resp).0, 403);
}

fn counted(entry: &str, outcome: &str) -> f64 {
    let series =
        format!("kubeclaw_broker_requests_total{{entry=\"{entry}\",outcome=\"{outcome}\"}} ");
    crate::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix(series.as_str()))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0.0)
}

/// C8: an adapter-level 400 is counted as the Rust plane counts the same request. A CONNECT whose authority the
/// handler cannot use is `none`/`bad_request` there (`connect::handle` records every response); a request line hyper
/// refuses before any handler is counted nowhere.
#[tokio::test]
async fn adapter_level_400s_are_counted_as_the_rust_plane_counts_them() {
    let _series = super::super::NONE_SERIES.lock().await;
    let r = rig();
    let before = counted("none", "bad_request");
    let resp = r.check(check_req("CONNECT", "", "no-port", &[])).await;
    assert_eq!(deny_status(&resp).0, 400);
    assert_eq!(counted("none", "bad_request"), before + 1.0, "CONNECT");
    // An authority hyper refuses itself is counted nowhere.
    let resp = r.check(check_req("CONNECT", "", "a b:443", &[])).await;
    assert_eq!(deny_status(&resp).0, 400);
    let resp = r.check(get("/e/x y", &[])).await;
    assert_eq!(deny_status(&resp).0, 400);
    let resp = r.check(get("", &[])).await;
    assert_eq!(deny_status(&resp).0, 400);
    assert_eq!(
        counted("none", "bad_request"),
        before + 1.0,
        "a request line hyper refuses is not counted"
    );
}

// ---------------------------------------------------------------------------
// The task target scope and catalog rules: one decision, two planes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scoped_requests_decide_identically_through_the_adapter() {
    const ROOT: &str = "3f2b6d1e-8a54-4c1f-9d57-0a1b2c3d4e5f";
    let _serial = crate::decision::REFUSAL_SERIAL.lock().await;
    init();
    let mut entry = host_entry(
        "s-adp-sc",
        "api.test",
        443,
        "https",
        serde_json::json!("header"),
    );
    entry["requests"] = serde_json::json!({"deny": [{"methods": ["*"], "path": "/admin/**"}]});
    let catalog = Catalog::from_json(&serde_json::json!({ "entries": [entry] })).unwrap();
    let ring = KeyRing::generate("k1");
    let store = Arc::new(CountingStore(AtomicUsize::new(0)));
    let mut answers: HashMap<String, Vec<IpAddr>> = HashMap::new();
    answers.insert("api.test".into(), vec!["93.184.216.34".parse().unwrap()]);
    let state = testkit::state_with_ranges(
        catalog.entries,
        &["10.96.0.0/12".parse().unwrap()],
        ring.clone(),
        Arc::new(MapResolver(Mutex::new(answers))),
        store.clone(),
    );
    let book = Arc::new(SlotBook::new(Instant::now, Duration::from_secs(6)));
    let svc = AuthzService::new(state.clone(), book.clone());
    let mint = |targets: serde_json::Value| {
        let scope = crate::TargetScope::parse(&serde_json::json!({ "targets": targets })).unwrap();
        ring.mint_job_with_services(
            uuid::Uuid::from_u128(1),
            "user:adp",
            &[CredentialId("s-adp-sc".into())],
            "",
            &[],
            Duration::from_secs(60),
            &crate::ScopeClaim::Scoped {
                root: ROOT.parse().unwrap(),
                scope: Arc::new(scope),
            },
        )
        .unwrap()
    };
    let in_scope = mint(serde_json::json!([{"host": "api.test"}]));
    let elsewhere = mint(serde_json::json!([{"host": "other.example.com"}]));
    let lines = || audit_lines("entry=s-adp-sc ");
    // Each request goes through `decide` and through the adapter; deny status and body, and the audit line, are equal.
    for (path, token, expect_status) in [
        ("/s-adp-sc/admin/x?q=1", &in_scope, 403u16),
        ("/s-adp-sc/v1/x", &elsewhere, 403),
    ] {
        let headers = [("x-kubeclaw-token", token.as_bytes())];
        let req = get(path, &headers);
        let meta = to_request_meta(&req).unwrap();
        let before = lines().len();
        let direct =
            crate::decision::decide(&crate::decision::DecisionCtx::new(&state), meta).await;
        let crate::decision::Verdict::Deny(deny) = direct else {
            panic!("expected a Deny for {path}");
        };
        let resp = svc.check(Request::new(req)).await.unwrap().into_inner();
        let (status, body) = deny_status(&resp);
        assert_eq!(status, deny.status.as_u16());
        assert_eq!(status, expect_status);
        let crate::decision::DenyBody::Text(text) = &deny.body else {
            panic!("text body expected");
        };
        assert_eq!(&body, text);
        let new = lines()[before..].to_vec();
        assert_eq!(new.len(), 2, "{new:?}");
        assert_eq!(new[0], new[1]);
        assert!(new[0].contains(&format!("scope_root={ROOT}")));
        assert!(!new[0].contains("q=1") && !new[0].contains("/x"));
    }
    // An allowed request carries the method-override header removals on the adapter response.
    let headers = [
        ("x-kubeclaw-token", in_scope.as_bytes()),
        ("x-http-method-override", b"DELETE".as_slice()),
    ];
    let resp = svc
        .check(Request::new(get("/s-adp-sc/v1/x", &headers)))
        .await
        .unwrap()
        .into_inner();
    let ok = ok_of(&resp);
    assert!(
        ok.headers_to_remove
            .iter()
            .any(|h| h == "x-http-method-override"),
        "{:?}",
        ok.headers_to_remove
    );
}

// ---------------------------------------------------------------------------
// The job gate on the Envoy plane
// ---------------------------------------------------------------------------

use crate::decision::{BindingMode, JobGate};
use crate::job_registry::{Fetch, JobRegistry, RegistryTransport};

struct FixedRegistry(Fetch);

impl RegistryTransport for FixedRegistry {
    fn fetch(
        &self,
        _jid: uuid::Uuid,
        _timeout: Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Fetch> + Send + '_>> {
        let answer = self.0;
        Box::pin(async move { answer })
    }
}

fn gated(answer: Fetch, mode: BindingMode) -> Rig {
    let registry = JobRegistry::new(Arc::new(FixedRegistry(answer)), Duration::from_secs(60));
    rig_with(Some(JobGate::new(Some(Arc::new(registry)), mode)))
}

impl Rig {
    fn job_token(&self, n: u128, creds: &[&str]) -> String {
        let creds: Vec<CredentialId> = creds
            .iter()
            .map(|c| CredentialId((*c).to_string()))
            .collect();
        self.ring
            .mint_job_with_services(
                uuid::Uuid::from_u128(n),
                "user:alice",
                &creds,
                "",
                &[],
                Duration::from_secs(60),
                &crate::ScopeClaim::Unscoped,
            )
            .unwrap()
    }
}

/// `req` with its source address replaced (or removed).
fn from_source(mut req: CheckRequest, source: Option<(&str, u32)>) -> CheckRequest {
    let attrs = req.attributes.as_mut().unwrap();
    attrs.source = source.map(|(ip, port)| Peer {
        address: Some(Address {
            address: Some(AddrKind::SocketAddress(SocketAddress {
                address: ip.into(),
                port_specifier: Some(PortSpecifier::PortValue(port)),
                ..Default::default()
            })),
        }),
        ..Default::default()
    });
    req
}

fn binding_count(mode: &str, outcome: &str) -> u64 {
    let want =
        format!("kubeclaw_broker_pod_binding_total{{mode=\"{mode}\",outcome=\"{outcome}\"}} ");
    crate::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix(&want))
        .and_then(|v| v.trim().parse().ok())
        .unwrap()
}

#[tokio::test]
async fn source_address_becomes_the_peer() {
    let _g = crate::decision::JOB_SERIAL.lock().await;
    let r = gated(
        Fetch::Live(Some("10.1.2.3".parse().unwrap())),
        BindingMode::Enforce,
    );
    let token = r.job_token(0xe1, &["s-hdr"]);
    let headers = [("x-kubeclaw-token", token.as_bytes())];
    let req = || get("/s-hdr/v1/x", &headers);
    // The source Envoy reports is the pod: the registered address matches and the request is admitted.
    let resp = r
        .check(from_source(req(), Some(("10.1.2.3", 40_000))))
        .await;
    ok_of(&resp);
    // The port never matters, and an IPv4-mapped IPv6 source is the IPv4 address.
    ok_of(&r.check(from_source(req(), Some(("10.1.2.3", 1)))).await);
    ok_of(
        &r.check(from_source(req(), Some(("::ffff:10.1.2.3", 7))))
            .await,
    );
    // Another pod is refused with the pod-binding text.
    let resp = r
        .check(from_source(req(), Some(("10.1.2.9", 40_000))))
        .await;
    let denied = denied_of(&resp);
    assert_eq!(denied.status.as_ref().unwrap().code, 403);
    assert_eq!(denied.body, "this token cannot be used from this pod");
}

/// A forged `x-forwarded-for`, `forwarded` or `x-real-ip` header (any client can send one) never changes the peer: only
/// `attributes.source` does.
#[tokio::test]
async fn a_forged_forwarded_header_does_not_change_the_peer() {
    let _g = crate::decision::JOB_SERIAL.lock().await;
    let r = gated(
        Fetch::Live(Some("10.1.2.3".parse().unwrap())),
        BindingMode::Enforce,
    );
    let token = r.job_token(0xe4, &["s-hdr"]);
    let forged = |ip: &str| {
        let forwarded = format!("for={ip};proto=http");
        let mut h: Vec<(&'static str, Vec<u8>)> =
            vec![("x-kubeclaw-token", token.clone().into_bytes())];
        h.push(("x-forwarded-for", ip.as_bytes().to_vec()));
        h.push(("forwarded", forwarded.into_bytes()));
        h.push(("x-real-ip", ip.as_bytes().to_vec()));
        h
    };
    let build = |ip: &str, source: Option<(&str, u32)>| {
        let owned = forged(ip);
        let headers: Vec<(&str, &[u8])> = owned.iter().map(|(k, v)| (*k, v.as_slice())).collect();
        from_source(get("/s-hdr/v1/x", &headers), source)
    };
    // The real source is the registered pod; the headers name another address: admitted.
    ok_of(&r.check(build("10.9.9.9", Some(("10.1.2.3", 40_000)))).await);
    // The real source is another pod; the headers name the registered address: refused.
    let resp = r.check(build("10.1.2.3", Some(("10.1.2.9", 40_000)))).await;
    assert_eq!(denied_of(&resp).status.as_ref().unwrap().code, 403);
    // No source at all: the headers are not a substitute.
    let before = binding_count("enforce", "peer_missing");
    let resp = r.check(build("10.1.2.3", None)).await;
    assert_eq!(denied_of(&resp).status.as_ref().unwrap().code, 403);
    assert_eq!(binding_count("enforce", "peer_missing"), before + 1);
}

#[tokio::test]
async fn a_missing_source_address_is_peer_missing() {
    let _g = crate::decision::JOB_SERIAL.lock().await;
    let r = gated(
        Fetch::Live(Some("10.1.2.3".parse().unwrap())),
        BindingMode::Enforce,
    );
    let token = r.job_token(0xe2, &["s-hdr"]);
    let headers = [("x-kubeclaw-token", token.as_bytes())];
    let before = binding_count("enforce", "peer_missing");
    let resp = r
        .check(from_source(get("/s-hdr/v1/x", &headers), None))
        .await;
    let denied = denied_of(&resp);
    assert_eq!(denied.status.as_ref().unwrap().code, 403);
    assert_eq!(denied.body, "this token cannot be used from this pod");
    assert_eq!(binding_count("enforce", "peer_missing"), before + 1);
    // An unparsable address is no address either.
    let before = binding_count("enforce", "peer_missing");
    let resp = r
        .check(from_source(
            get("/s-hdr/v1/x", &headers),
            Some(("not-an-ip", 1)),
        ))
        .await;
    assert_eq!(denied_of(&resp).status.as_ref().unwrap().code, 403);
    assert_eq!(binding_count("enforce", "peer_missing"), before + 1);
    // Audit lets an unscoped token through and counts it.
    let r = gated(
        Fetch::Live(Some("10.1.2.3".parse().unwrap())),
        BindingMode::Audit,
    );
    let token = r.job_token(0xe3, &["s-hdr"]);
    let headers = [("x-kubeclaw-token", token.as_bytes())];
    let before = binding_count("audit", "peer_missing");
    ok_of(
        &r.check(from_source(get("/s-hdr/v1/x", &headers), None))
            .await,
    );
    assert_eq!(binding_count("audit", "peer_missing"), before + 1);
}

/// The ext_authz timeout in every shipped Envoy configuration stays at or above two seconds and above the registry
/// step budget (so a slow registry is answered by the broker, not cut off by Envoy), and a failed check never admits.
#[test]
fn the_shipped_ext_authz_timeout_is_at_least_two_seconds_and_above_the_refetch_budget() {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let copies = [
        "envoy/envoy.yaml",
        "../../deploy/components/envoy-egress/envoy.yaml",
        "../../charts/kubeclaw/files/envoy.yaml",
    ];
    for copy in copies {
        let text = std::fs::read_to_string(manifest.join(copy)).unwrap();
        let at = text
            .find("name: envoy.filters.http.ext_authz")
            .unwrap_or_else(|| panic!("{copy}: no ext_authz filter"));
        let block: String = text[at..].lines().take(14).collect::<Vec<_>>().join("\n");
        let timeout = block
            .lines()
            .find_map(|l| l.trim().strip_prefix("timeout:"))
            .unwrap_or_else(|| panic!("{copy}: no timeout in the ext_authz block"))
            .trim()
            .to_string();
        let timeout = if let Some(ms) = timeout.strip_suffix("ms") {
            Duration::from_millis(ms.parse().unwrap())
        } else {
            let secs = timeout
                .strip_suffix('s')
                .unwrap_or_else(|| panic!("{copy}: {timeout}"));
            Duration::from_secs_f64(secs.parse().unwrap())
        };
        assert!(timeout >= Duration::from_secs(2), "{copy}: {timeout:?}");
        assert!(
            timeout > crate::job_registry::REGISTRY_STEP_BUDGET,
            "{copy}: {timeout:?}"
        );
        assert!(
            block.contains("failure_mode_allow: false"),
            "{copy}: a failed check must refuse"
        );
    }
}
