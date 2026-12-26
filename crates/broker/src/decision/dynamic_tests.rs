//! Unit tests of the dynamic-service decision. Each asserts the `Verdict`, the audit line it emitted and how often the
//! secret store was read.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::super::{
    testkit, Allow, DecisionCtx, Deny, DenyBody, Mode, RequestMeta, Route, Scheme, TimeoutClass,
    Verdict,
};
use crate::connect::Resolver;
use crate::dynamic::DynamicEgress;
use crate::egress_report::Reason;
use crate::secrets::{
    HostBinding, SecretError, SecretLocator, SecretStore, StoredSecret, CODE_BINDING_MISMATCH,
    CODE_DESTINATION_DENIED, CODE_SECRET_MISSING, CODE_SECRET_STORE_UNAVAILABLE,
};
use crate::service_policy::ServicePolicy;
use crate::token::{Claims, KeyRing, ServicePosition, SvcDescriptor, SvcSecret, TYP_BROKER};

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

/// What the store answers for every locator; counts reads.
enum Outcome {
    Value(&'static str, Option<HostBinding>),
    NotFound,
    Unavailable,
}

struct Store {
    outcome: Outcome,
    reads: AtomicUsize,
}

impl Store {
    fn new(outcome: Outcome) -> Arc<Store> {
        Arc::new(Store {
            outcome,
            reads: AtomicUsize::new(0),
        })
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl SecretStore for Store {
    async fn get(&self, _r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        match &self.outcome {
            Outcome::Value(v, b) => Ok(StoredSecret {
                value: Zeroizing::new((*v).to_string()),
                binding: b.clone(),
            }),
            Outcome::NotFound => Err(SecretError::NotFound),
            Outcome::Unavailable => Err(SecretError::Unavailable("scripted outage".into())),
        }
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
    store: Arc<Store>,
}

fn policy() -> ServicePolicy {
    ServicePolicy {
        host_patterns: vec!["*.acme.test".to_string()],
        ports: vec![443],
        max_services_per_user: 20,
        allow_private_cidrs: Vec::new(),
    }
}

fn rig(answers: &[(&str, &[&str])], policy: Option<ServicePolicy>, outcome: Outcome) -> Rig {
    let _ = crate::proxy::LOG_LINES.get_or_init(Default::default);
    let ring = KeyRing::generate("k1");
    let store = Store::new(outcome);
    let resolver = MapResolver::with(answers);
    let internal: Vec<ipnet::Ipv4Net> = vec!["10.96.0.0/12".parse().unwrap()];
    let mut state = testkit::state_with_ranges(
        Vec::new(),
        &internal,
        ring.clone(),
        resolver.clone(),
        store.clone(),
    );
    let dynamic = DynamicEgress::new(policy, &internal, None, None, resolver).unwrap();
    Arc::get_mut(&mut state).unwrap().dynamic = Some(Arc::new(dynamic));
    Rig { state, ring, store }
}

fn operator_desc(id: Uuid, position: ServicePosition) -> SvcDescriptor {
    SvcDescriptor {
        id,
        owner: None,
        host: "api.acme.test".to_string(),
        port: 443,
        path_prefix: "/v1".to_string(),
        position,
        secret: SvcSecret::Managed {
            key: "shared-key".to_string(),
        },
        template: false,
    }
}

fn user_desc(id: Uuid, owner: Uuid) -> SvcDescriptor {
    SvcDescriptor {
        owner: Some(owner),
        secret: SvcSecret::Managed {
            key: id.to_string(),
        },
        ..operator_desc(id, ServicePosition::Bearer)
    }
}

fn token(rig: &Rig, pri: &str, svc: Vec<SvcDescriptor>) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let claims = Claims {
        tsc: None,
        sub: "user:alice".to_string(),
        workload: "job-1".to_string(),
        creds: Vec::new(),
        exp: now + 300,
        typ: TYP_BROKER.to_string(),
        pri: pri.to_string(),
        svc,
        svc_exp: now + 300,
        tid: String::new(),
        jid: String::new(),
    };
    rig.ring.sign_claims_unchecked_for_tests(&claims).unwrap()
}

fn meta(target: &str, token: Option<&str>, body: Option<&'static [u8]>) -> RequestMeta {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, HeaderValue::from_static("broker.test"));
    headers.insert("x-client", HeaderValue::from_static("keep"));
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer attacker"),
    );
    if let Some(t) = token {
        headers.insert(
            HeaderName::from_static("x-kubeclaw-token"),
            HeaderValue::from_str(t).unwrap(),
        );
    }
    RequestMeta {
        mode: Mode::Path,
        method: Method::POST,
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

fn code_of(d: &Deny) -> &'static str {
    match &d.body {
        DenyBody::Coded { code, .. } => code,
        other => panic!("not a coded body: {other:?}"),
    }
}

fn sock(list: &[&str], port: u16) -> Vec<SocketAddr> {
    list.iter()
        .map(|ip| SocketAddr::new(ip.parse().unwrap(), port))
        .collect()
}

fn audit_lines(svc: Uuid) -> Vec<String> {
    let needle = format!("entry=svc:{svc} ");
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

const GOOD: &[(&str, &[&str])] = &[("api.acme.test", &["93.184.216.34"])];

fn set_value<'a>(a: &'a Allow, name: &str) -> Vec<&'a HeaderValue> {
    a.set_headers
        .iter()
        .filter(|(n, _)| n == name)
        .map(|(_, v)| v)
        .collect()
}

#[tokio::test]
async fn dynamic_allow_joins_prefix_and_stamps_bearer() {
    let r = rig(GOOD, None, Outcome::Value("sk-1", None));
    let id = Uuid::new_v4();
    let t = token(&r, "", vec![operator_desc(id, ServicePosition::Bearer)]);
    let a = allow(run(&r, meta(&format!("/s/{id}/chat?x=1"), Some(&t), None)).await);
    assert_eq!(a.route, Route::Dynamic);
    assert_eq!(a.entry_id, format!("svc:{id}"));
    assert_eq!(a.dial, sock(&["93.184.216.34"], 443));
    assert_eq!(a.scheme, Scheme::Tls);
    assert_eq!(a.timeout, TimeoutClass::Public);
    assert_eq!(a.authority, "api.acme.test:443");
    assert_eq!(a.path_and_query, "/v1/chat?x=1");
    let auth = set_value(&a, "authorization");
    assert_eq!(auth.len(), 1);
    assert_eq!(auth[0], "Bearer sk-1");
    assert!(auth[0].is_sensitive());
    assert!(a.body.is_none() && !a.needs_body);
    let ids = a.audit.dynamic.as_ref().unwrap();
    assert_eq!((ids.svc, ids.owner), (id, None));
    assert_eq!(a.audit.dest, "api.acme.test:443");
    assert!(!format!("{a:?}").contains("sk-1"));
    let sent = a.apply_headers(&meta("/x", Some(&t), None).headers);
    assert_eq!(sent.get(header::AUTHORIZATION).unwrap(), "Bearer sk-1");
    assert!(sent.contains_key("x-client"));
    for gone in ["host", "x-kubeclaw-token"] {
        assert!(!sent.contains_key(gone), "{gone} must not reach upstream");
    }
    assert_eq!(r.store.reads(), 1);
}

#[tokio::test]
async fn dynamic_positions_header_basic_body_query_jsonbody() {
    let r = rig(GOOD, None, Outcome::Value("sk-9", None));
    let id = Uuid::new_v4();
    let run_with = |position: ServicePosition, target: String, body: Option<&'static [u8]>| {
        let t = token(&r, "", vec![operator_desc(id, position)]);
        let mut m = meta(&target, Some(&t), body);
        m.headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        run(&r, m)
    };
    let base = format!("/s/{id}/p");
    let a = allow(
        run_with(
            ServicePosition::Header {
                name: "x-api-key".into(),
            },
            base.clone(),
            None,
        )
        .await,
    );
    assert_eq!(set_value(&a, "x-api-key")[0], "sk-9");
    let a = allow(
        run_with(
            ServicePosition::Basic {
                username: "bob".into(),
            },
            base.clone(),
            None,
        )
        .await,
    );
    let basic = set_value(&a, "authorization")[0]
        .to_str()
        .unwrap()
        .to_string();
    assert!(basic.starts_with("Basic "), "{basic}");
    let a = allow(
        run_with(
            ServicePosition::Body { field: "k".into() },
            base.clone(),
            Some(b"a=1&k=attacker"),
        )
        .await,
    );
    assert_eq!(a.body.as_deref(), Some(&b"a=1&k=sk-9"[..]));
    let a = allow(
        run_with(
            ServicePosition::Query {
                param: "api_key".into(),
            },
            format!("{base}?keep=1&api_key=attacker"),
            None,
        )
        .await,
    );
    assert_eq!(a.path_and_query, "/v1/p?keep=1&api_key=sk-9");
    let a = allow(
        run_with(
            ServicePosition::JsonBody {
                field: "key".into(),
            },
            base,
            Some(br#"{"n":1}"#),
        )
        .await,
    );
    let body = String::from_utf8(a.body.unwrap().to_vec()).unwrap();
    assert!(body.contains(r#""key":"sk-9""#), "{body}");
}

#[tokio::test]
async fn dynamic_body_position_without_a_body_asks_for_it_and_reads_nothing() {
    let r = rig(GOOD, None, Outcome::Value("sk-9", None));
    let id = Uuid::new_v4();
    let t = token(
        &r,
        "",
        vec![operator_desc(
            id,
            ServicePosition::Body { field: "k".into() },
        )],
    );
    let a = allow(run(&r, meta(&format!("/s/{id}/p"), Some(&t), None)).await);
    assert!(a.needs_body && a.dial.is_empty() && a.set_headers.is_empty());
    assert_eq!(r.store.reads(), 0);
}

#[tokio::test]
async fn dynamic_no_policy_403_service_not_authorized() {
    let r = rig(GOOD, None, Outcome::Value("sk-1", None));
    let (id, owner) = (Uuid::new_v4(), Uuid::new_v4());
    let t = token(&r, &owner.to_string(), vec![user_desc(id, owner)]);
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(text_of(&d), "service not authorized");
    assert_eq!(r.store.reads(), 0);
    let lines = audit_lines(id);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("dest=api.acme.test:443 decision=denied reason=not_admitted"),
        "{}",
        lines[0]
    );
}

#[tokio::test]
async fn dynamic_missing_token_401() {
    let r = rig(GOOD, None, Outcome::Value("sk-1", None));
    let id = Uuid::new_v4();
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), None, None)).await);
    assert_eq!(d.status, StatusCode::UNAUTHORIZED);
    assert_eq!(text_of(&d), "missing capability token");
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some("not-a-token"), None)).await);
    assert_eq!(d.status, StatusCode::UNAUTHORIZED);
    assert_eq!(text_of(&d), "invalid token");
    assert_eq!(r.store.reads(), 0);
    assert!(audit_lines(id).is_empty());
}

#[tokio::test]
async fn dynamic_svc_not_in_token_403() {
    let r = rig(GOOD, None, Outcome::Value("sk-1", None));
    let (carried, asked) = (Uuid::new_v4(), Uuid::new_v4());
    let t = token(
        &r,
        "",
        vec![operator_desc(carried, ServicePosition::Bearer)],
    );
    let d = deny(run(&r, meta(&format!("/s/{asked}/x"), Some(&t), None)).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(text_of(&d), "service not authorized");
    assert_eq!(r.store.reads(), 0);
    let lines = audit_lines(asked);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("owner=- dest=- decision=denied reason=not_admitted"),
        "{}",
        lines[0]
    );
}

#[tokio::test]
async fn dynamic_owner_mismatch_403_and_no_secret_read() {
    let r = rig(GOOD, Some(policy()), Outcome::Value("sk-1", None));
    let (id, owner, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let t = token(&r, &other.to_string(), vec![user_desc(id, owner)]);
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(text_of(&d), "service not authorized");
    assert_eq!(r.store.reads(), 0);
    assert_eq!(audit_lines(id).len(), 1);
}

#[tokio::test]
async fn dynamic_traversal_and_backslash_400() {
    let r = rig(GOOD, None, Outcome::Value("sk-1", None));
    let id = Uuid::new_v4();
    let t = token(&r, "", vec![operator_desc(id, ServicePosition::Bearer)]);
    for tail in ["a/../b", "a/%2e%2e/b", "a\\b"] {
        let d = deny(run(&r, meta(&format!("/s/{id}/{tail}"), Some(&t), None)).await);
        assert_eq!(d.status, StatusCode::BAD_REQUEST, "{tail}");
        assert_eq!(text_of(&d), "path traversal is not allowed");
    }
    assert_eq!(r.store.reads(), 0);
    assert_eq!(audit_lines(id).len(), 3);
}

#[tokio::test]
async fn dynamic_json_precheck_400_before_secret_read() {
    let r = rig(GOOD, None, Outcome::Value("sk-1", None));
    let id = Uuid::new_v4();
    let t = token(
        &r,
        "",
        vec![operator_desc(
            id,
            ServicePosition::JsonBody {
                field: "key".into(),
            },
        )],
    );
    let mut m = meta(&format!("/s/{id}/x"), Some(&t), Some(b"{}"));
    m.headers
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    let d = deny(run(&r, m).await);
    assert_eq!(d.status, StatusCode::BAD_REQUEST);
    assert_eq!(text_of(&d), "request malformed");
    assert_eq!(r.store.reads(), 0);
}

#[tokio::test]
async fn dynamic_secret_missing_424_coded() {
    let r = rig(GOOD, None, Outcome::NotFound);
    let id = Uuid::new_v4();
    let t = token(&r, "", vec![operator_desc(id, ServicePosition::Bearer)]);
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(d.status, StatusCode::FAILED_DEPENDENCY);
    assert_eq!(code_of(&d), CODE_SECRET_MISSING);
    assert_eq!(d.reason, Reason::NoCredential);
    assert!(audit_lines(id)[0].contains("decision=denied reason=no_credential"));
}

#[tokio::test]
async fn dynamic_secret_unavailable_503_coded() {
    let r = rig(GOOD, None, Outcome::Unavailable);
    let id = Uuid::new_v4();
    let t = token(&r, "", vec![operator_desc(id, ServicePosition::Bearer)]);
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(d.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(code_of(&d), CODE_SECRET_STORE_UNAVAILABLE);
}

#[tokio::test]
async fn dynamic_binding_mismatch_403_coded() {
    let wrong = HostBinding {
        host: "other.acme.test".to_string(),
        port: 443,
    };
    let r = rig(GOOD, Some(policy()), Outcome::Value("sk-1", Some(wrong)));
    let (id, owner) = (Uuid::new_v4(), Uuid::new_v4());
    let t = token(&r, &owner.to_string(), vec![user_desc(id, owner)]);
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(code_of(&d), CODE_BINDING_MISMATCH);
    assert_eq!(r.store.reads(), 1);
    assert!(audit_lines(id)[0].contains(&format!("owner={owner} ")));
}

#[tokio::test]
async fn dynamic_ip_literal_host_destination_denied() {
    let r = rig(GOOD, None, Outcome::Value("sk-1", None));
    let id = Uuid::new_v4();
    let mut desc = operator_desc(id, ServicePosition::Bearer);
    desc.host = "10.1.2.3".to_string();
    let t = token(&r, "", vec![desc]);
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(code_of(&d), CODE_DESTINATION_DENIED);
    assert_eq!(d.reason, Reason::DenyList);
    assert_eq!(r.store.reads(), 0);
    assert!(audit_lines(id)[0].contains("decision=denied reason=deny_list"));
}

#[tokio::test]
async fn dynamic_all_denied_403_destination_denied_coded() {
    let r = rig(
        &[
            ("api.acme.test", &["127.0.0.1", "10.96.0.9", "192.168.1.1"]),
            ("six.acme.test", &["2001:db8::1"]),
        ],
        None,
        Outcome::Value("sk-1", None),
    );
    let id = Uuid::new_v4();
    let t = token(&r, "", vec![operator_desc(id, ServicePosition::Bearer)]);
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(code_of(&d), CODE_DESTINATION_DENIED);
    assert_eq!(d.reason, Reason::DenyList);
    // The secret was read before the lookup, as the handler always did.
    assert_eq!(r.store.reads(), 1);
    assert!(audit_lines(id)[0].contains("decision=denied reason=deny_list"));
    let id6 = Uuid::new_v4();
    let mut desc = operator_desc(id6, ServicePosition::Bearer);
    desc.host = "six.acme.test".to_string();
    let t = token(&r, "", vec![desc]);
    let d = deny(run(&r, meta(&format!("/s/{id6}/x"), Some(&t), None)).await);
    assert_eq!(d.reason, Reason::NotIpv4);
}

#[tokio::test]
async fn dynamic_dns_failure_502_error() {
    let r = rig(&[], None, Outcome::Value("sk-1", None));
    let id = Uuid::new_v4();
    let t = token(&r, "", vec![operator_desc(id, ServicePosition::Bearer)]);
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(d.status, StatusCode::BAD_GATEWAY);
    assert_eq!(text_of(&d), "upstream request failed");
    assert_eq!(d.reason, Reason::DnsFailed);
    let lines = audit_lines(id);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("decision=error reason=dns_failed"),
        "{}",
        lines[0]
    );
}

#[tokio::test]
async fn dynamic_mixed_answer_survivor_order() {
    let r = rig(
        &[(
            "api.acme.test",
            &["10.96.0.9", "93.184.216.34", "127.0.0.1", "93.184.216.35"],
        )],
        None,
        Outcome::Value("sk-1", None),
    );
    let id = Uuid::new_v4();
    let t = token(&r, "", vec![operator_desc(id, ServicePosition::Bearer)]);
    let a = allow(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(a.dial, sock(&["93.184.216.34", "93.184.216.35"], 443));
}

/// Pins the client-visible text of every dynamic coded refusal (the old `coded_refusal` test no longer does).
#[test]
fn dynamic_coded_refusal_texts_are_exact() {
    let cases = [
        (CODE_SECRET_MISSING, "secret missing"),
        (CODE_BINDING_MISMATCH, "secret binding mismatch"),
        (CODE_SECRET_STORE_UNAVAILABLE, "secret store unavailable"),
        (CODE_DESTINATION_DENIED, "destination not allowed"),
    ];
    for (code, text) in cases {
        let d = super::coded(StatusCode::FORBIDDEN, code, "detail", Reason::NoCredential);
        assert_eq!(d.body, DenyBody::Coded { code, text }, "{code}");
    }
    let d = super::coded(
        StatusCode::FORBIDDEN,
        "unmapped_code",
        "detail",
        Reason::NoCredential,
    );
    assert_eq!(
        d.body,
        DenyBody::Coded {
            code: "unmapped_code",
            text: "refused"
        }
    );
}

#[tokio::test]
async fn dynamic_cluster_is_tls_public_and_json_body_without_a_body_asks_for_it() {
    use super::super::Cluster;
    let r = rig(GOOD, None, Outcome::Value("sk-9", None));
    let id = Uuid::new_v4();
    let t = token(&r, "", vec![operator_desc(id, ServicePosition::Bearer)]);
    let a = allow(run(&r, meta(&format!("/s/{id}/p"), Some(&t), None)).await);
    assert_eq!(Cluster::of(&a), Cluster::TlsPublic);
    assert_eq!(a.host_header(), "api.acme.test");
    let id = Uuid::new_v4();
    let t = token(
        &r,
        "",
        vec![operator_desc(
            id,
            ServicePosition::JsonBody { field: "k".into() },
        )],
    );
    let reads = r.store.reads();
    let a = allow(run(&r, meta(&format!("/s/{id}/p"), Some(&t), None)).await);
    assert!(a.needs_body && a.dial.is_empty() && a.cap.is_none());
    assert!(a.set_headers.is_empty() && a.body.is_none());
    assert_eq!(r.store.reads(), reads);
}

#[tokio::test]
async fn dynamic_path_equals_what_the_url_parser_sends() {
    let r = rig(GOOD, None, Outcome::Value("sk-9", None));
    let id = Uuid::new_v4();
    let t = token(&r, "", vec![operator_desc(id, ServicePosition::Bearer)]);
    for rest in [
        "/a/./b",
        "/a/%2e/b",
        "/a/b/.",
        "/a%20b/c?q=1&r=x y",
        "/caf%c3%a9/%7e/x?z=%41",
    ] {
        let a = allow(run(&r, meta(&format!("/s/{id}{rest}"), Some(&t), None)).await);
        let url = reqwest::Url::parse(&format!("https://api.acme.test:443/v1{rest}")).unwrap();
        let mut sent = url.path().to_string();
        if let Some(q) = url.query() {
            sent.push('?');
            sent.push_str(q);
        }
        assert_eq!(a.path_and_query, sent, "{rest}");
    }
}

const SCOPE_ROOT: &str = "3f2b6d1e-8a54-4c1f-9d57-0a1b2c3d4e5f";

fn scoped_token(rig: &Rig, targets: serde_json::Value, svc: Vec<SvcDescriptor>) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let scope = crate::TargetScope::parse(&serde_json::json!({ "targets": targets })).unwrap();
    let claims = Claims {
        tsc: Some(crate::token::TaskScopeClaim {
            root: SCOPE_ROOT.to_string(),
            scope,
        }),
        sub: "user:alice".to_string(),
        workload: uuid::Uuid::from_u128(1).to_string(),
        creds: Vec::new(),
        exp: now + 300,
        typ: crate::token::TYP_BROKER_SCOPED.to_string(),
        pri: String::new(),
        svc,
        svc_exp: now + 300,
        tid: String::new(),
        jid: uuid::Uuid::from_u128(1).to_string(),
    };
    rig.ring.sign_claims_unchecked_for_tests(&claims).unwrap()
}

#[tokio::test]
async fn dynamic_host_outside_the_scope() {
    let _s = super::super::REFUSAL_SERIAL.lock().await;
    let r = rig(GOOD, None, Outcome::Value("sk-1", None));
    let id = Uuid::new_v4();
    let t = scoped_token(
        &r,
        serde_json::json!([{"host": "other.acme.test"}]),
        vec![operator_desc(id, ServicePosition::Bearer)],
    );
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some(&t), Some(b"{}"))).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::OutOfScope);
    assert_eq!(text_of(&d), "destination outside the task target scope");
    assert_eq!(r.store.reads(), 0, "a refusal reads no secret");
    let lines = audit_lines(id);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("reason=out_of_scope scope_root="),
        "{lines:?}"
    );
    // A port outside the target's ports is outside as well.
    let t = scoped_token(
        &r,
        serde_json::json!([{"host": "api.acme.test", "ports": [8443]}]),
        vec![operator_desc(id, ServicePosition::Bearer)],
    );
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some(&t), Some(b"{}"))).await);
    assert_eq!(d.reason, Reason::OutOfScope);
    assert_eq!(r.store.reads(), 0);
}

#[tokio::test]
async fn dynamic_service_inside_the_scope_is_allowed_and_path_rules_apply_to_the_forwarded_path() {
    let _s = super::super::REFUSAL_SERIAL.lock().await;
    let r = rig(GOOD, None, Outcome::Value("sk-1", None));
    let id = Uuid::new_v4();
    let svc = || vec![operator_desc(id, ServicePosition::Bearer)];
    // In scope by name, no rules: allowed, dialled address is the resolved one.
    let t = scoped_token(&r, serde_json::json!([{"host": "*.acme.test"}]), svc());
    let a = allow(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(a.dial, sock(&["93.184.216.34"], 443));
    assert!(a.is_scoped());
    // The rules see the path as forwarded upstream, `/v1` prefix included.
    let rules = |path: &str| {
        serde_json::json!([{
            "host": "api.acme.test",
            "requests": {"allow": [{"methods": ["POST"], "path": path}]}
        }])
    };
    let t = scoped_token(&r, rules("/v1/ok/**"), svc());
    let a = allow(run(&r, meta(&format!("/s/{id}/ok/deep/er"), Some(&t), None)).await);
    assert!(a.is_scoped());
    let t = scoped_token(&r, rules("/ok/**"), svc());
    let d = deny(run(&r, meta(&format!("/s/{id}/ok/x"), Some(&t), None)).await);
    assert_eq!(d.reason, Reason::PathNotAllowed);
    assert_eq!(text_of(&d), "request not allowed by the task target scope");
    let lines = audit_lines(id);
    let line = lines.last().unwrap();
    assert!(line.contains("reason=path_not_allowed"), "{line}");
    assert!(!line.contains("/ok/x"), "never the path: {line}");
    // Hygiene on the raw forwarded path.
    let t = scoped_token(&r, rules("/v1/**"), svc());
    let d = deny(run(&r, meta(&format!("/s/{id}/a%2fb"), Some(&t), None)).await);
    assert_eq!(d.reason, Reason::PathNotAllowed);
    // A rule applies, so the method override headers are removed.
    let mut m = meta(&format!("/s/{id}/x"), Some(&t), None);
    m.headers
        .insert("x-http-method-override", HeaderValue::from_static("DELETE"));
    let a = allow(run(&r, m).await);
    assert!(a
        .remove_headers
        .contains(&HeaderName::from_static("x-http-method-override")));
}

#[tokio::test]
async fn a_scoped_dynamic_refusal_reads_no_secret_and_resolves_nothing() {
    let _s = super::super::REFUSAL_SERIAL.lock().await;
    // No answers at all: any lookup would fail with a DNS error, not a scope refusal.
    let r = rig(&[], None, Outcome::Value("sk-1", None));
    let id = Uuid::new_v4();
    let t = scoped_token(
        &r,
        serde_json::json!([{"host": "elsewhere.test"}]),
        vec![operator_desc(id, ServicePosition::Bearer)],
    );
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(d.reason, Reason::OutOfScope);
    assert_eq!(r.store.reads(), 0);
}

#[tokio::test]
async fn a_cidr_scope_filters_the_dynamic_dial_list() {
    let _s = super::super::REFUSAL_SERIAL.lock().await;
    let r = rig(
        &[("api.acme.test", &["93.184.216.34", "198.51.100.7"])],
        None,
        Outcome::Value("sk-1", None),
    );
    let id = Uuid::new_v4();
    let svc = || vec![operator_desc(id, ServicePosition::Bearer)];
    let t = scoped_token(
        &r,
        serde_json::json!([{"cidr": "198.51.100.0/24", "ports": [443]}]),
        svc(),
    );
    let a = allow(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(
        a.dial,
        sock(&["198.51.100.7"], 443),
        "only the in-scope address"
    );
    let t = scoped_token(
        &r,
        serde_json::json!([{"cidr": "203.0.113.0/24", "ports": [443]}]),
        svc(),
    );
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(d.reason, Reason::OutOfScope);
    assert_eq!(text_of(&d), "destination outside the task target scope");
}

#[tokio::test]
async fn a_scoped_token_without_the_descriptor_is_unchanged() {
    let r = rig(GOOD, None, Outcome::Value("sk-1", None));
    let id = Uuid::new_v4();
    let t = scoped_token(&r, serde_json::json!([{"host": "*.acme.test"}]), Vec::new());
    let d = deny(run(&r, meta(&format!("/s/{id}/x"), Some(&t), None)).await);
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(d.reason, Reason::NotAdmitted);
    assert_eq!(r.store.reads(), 0);
}

#[tokio::test]
async fn a_scoped_dynamic_refusal_line_never_carries_the_path_or_query() {
    let _s = super::super::REFUSAL_SERIAL.lock().await;
    let r = rig(GOOD, None, Outcome::Value("sk-1", None));
    let id = Uuid::new_v4();
    let svc = || vec![operator_desc(id, ServicePosition::Bearer)];
    let denying = serde_json::json!([{
        "host": "api.acme.test",
        "requests": {"deny": [{"methods": ["*"], "path": "/v1/api/**"}]}
    }]);
    let outside = serde_json::json!([{"host": "elsewhere.test"}]);
    for targets in [denying, outside] {
        let t = scoped_token(&r, targets, svc());
        let d = deny(
            run(
                &r,
                meta(
                    &format!("/s/{id}/api/secret-token-123?q=abc"),
                    Some(&t),
                    None,
                ),
            )
            .await,
        );
        assert!(matches!(
            d.reason,
            Reason::PathNotAllowed | Reason::OutOfScope
        ));
    }
    let lines = audit_lines(id);
    assert_eq!(lines.len(), 2, "{lines:?}");
    for line in &lines {
        assert!(
            !line.contains("secret-token-123") && !line.contains("q=abc") && !line.contains("/api"),
            "{line}"
        );
    }
}
