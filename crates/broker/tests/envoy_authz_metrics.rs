//! The deny counter of the ext_authz adapter: one denied Check moves `kubeclaw_broker_requests_total` by exactly one,
//! on the right `entry` and `outcome`. Metrics are process-global, so this binary runs one sequential test.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kubeclaw_broker::decision::{BindingMode, JobGate};
use kubeclaw_broker::job_registry::{Fetch, JobRegistry, RegistryTransport};

/// Both tests move process-global counters.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

use kubeclaw_broker::catalog::{Catalog, CredentialId};
use kubeclaw_broker::connect::Resolver;
use kubeclaw_broker::decision::testkit;
use kubeclaw_broker::envoy::api::envoy::config::core::v3::{
    HeaderMap as ProtoMap, HeaderValue as ProtoHv,
};
use kubeclaw_broker::envoy::api::envoy::service::auth::v3::attribute_context::{
    HttpRequest, Request as AttrRequest,
};
use kubeclaw_broker::envoy::api::envoy::service::auth::v3::authorization_server::Authorization;
use kubeclaw_broker::envoy::api::envoy::service::auth::v3::{AttributeContext, CheckRequest};
use kubeclaw_broker::envoy::authz::AuthzService;
use kubeclaw_broker::envoy::slots::SlotBook;
use kubeclaw_broker::secrets::{SecretError, SecretLocator, SecretStore, StoredSecret};
use kubeclaw_broker::token::KeyRing;

struct Fixed;

#[async_trait::async_trait]
impl Resolver for Fixed {
    async fn lookup(&self, _host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok(vec![SocketAddr::new(
            "93.184.216.34".parse::<IpAddr>().unwrap(),
            port,
        )])
    }
}

struct Store;

#[async_trait::async_trait]
impl SecretStore for Store {
    async fn get(&self, _r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        Ok(StoredSecret {
            value: zeroize::Zeroizing::new("sk-test".to_string()),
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

fn request(method: &str, path: &str, authority: &str, headers: &[(&str, String)]) -> CheckRequest {
    let mut list = vec![
        ProtoHv {
            key: ":method".into(),
            raw_value: method.into(),
            ..Default::default()
        },
        ProtoHv {
            key: ":authority".into(),
            raw_value: authority.into(),
            ..Default::default()
        },
    ];
    if method != "CONNECT" {
        list.push(ProtoHv {
            key: ":path".into(),
            raw_value: path.into(),
            ..Default::default()
        });
    }
    for (k, v) in headers {
        list.push(ProtoHv {
            key: (*k).into(),
            raw_value: v.clone().into_bytes(),
            ..Default::default()
        });
    }
    CheckRequest {
        attributes: Some(AttributeContext {
            request: Some(AttrRequest {
                time: None,
                http: Some(HttpRequest {
                    method: method.into(),
                    path: path.into(),
                    host: authority.into(),
                    header_map: Some(ProtoMap { headers: list }),
                    ..Default::default()
                }),
            }),
            ..Default::default()
        }),
    }
}

/// `(count of {entry, outcome}, sum over the whole family)` from the Prometheus text.
fn counts(entry: &str, outcome: &str) -> (u64, u64) {
    let text = kubeclaw_broker::metrics::render_all();
    let want =
        format!("kubeclaw_broker_requests_total{{entry=\"{entry}\",outcome=\"{outcome}\"}} ");
    let mut one = 0;
    let mut total = 0;
    for line in text
        .lines()
        .filter(|l| l.starts_with("kubeclaw_broker_requests_total{"))
    {
        let n: u64 = line.rsplit(' ').next().unwrap().parse().unwrap();
        total += n;
        if line.starts_with(&want) {
            one = n;
        }
    }
    (one, total)
}

#[tokio::test(flavor = "multi_thread")]
async fn one_denied_check_moves_the_request_counter_by_exactly_one() {
    let _serial = SERIAL.lock().await;
    let entries = vec![
        serde_json::json!({"id": "s-hdr", "host": "api.test", "port": 443, "position": "header",
            "base_url_envs": {}, "credential_ref": {"kind": "Secret", "name": "s", "key": "k"}}),
        serde_json::json!({"id": "s-body", "host": "api.test", "port": 443,
            "position": {"type": "body", "field": "f"},
            "base_url_envs": {}, "credential_ref": {"kind": "Secret", "name": "s", "key": "k"}}),
        serde_json::json!({"id": "t-db", "tunnel_host": "db.t.test", "tunnel_port": 5432}),
    ];
    let catalog = Catalog::from_json(&serde_json::json!({ "entries": entries })).unwrap();
    let ring = KeyRing::generate("k1");
    let state = testkit::state_with_ranges(
        catalog.entries,
        &["10.96.0.0/12".parse().unwrap()],
        ring.clone(),
        Arc::new(Fixed),
        Arc::new(Store),
    );
    let book = Arc::new(SlotBook::new(Instant::now, Duration::from_secs(600)));
    let svc = AuthzService::new(state, book.clone());
    let creds = |ids: &[&str]| {
        ids.iter()
            .map(|c| CredentialId((*c).to_string()))
            .collect::<Vec<_>>()
    };
    let token = ring
        .mint(
            "job-1",
            "user:m",
            &creds(&["s-hdr", "s-body"]),
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let tunnel = ring
        .mint_tunnel(
            "job-1",
            "user:m",
            &creds(&["t-db"]),
            Duration::from_secs(60),
        )
        .unwrap();
    let other = ring
        .mint(
            "job-1",
            "user:m",
            &creds(&["unrelated"]),
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();

    // (request, entry label, outcome)
    let denied: Vec<(CheckRequest, &str, &str)> = vec![
        (
            request("GET", "/s-hdr/x", "b", &[]),
            "s-hdr",
            "unauthenticated",
        ),
        (
            request("GET", "/s-hdr/x", "b", &[("x-kubeclaw-token", other)]),
            "s-hdr",
            "denied",
        ),
        (
            request(
                "GET",
                "/nope/x",
                "b",
                &[("x-kubeclaw-token", token.clone())],
            ),
            "none",
            "not_found",
        ),
        (
            request(
                "GET",
                "/s-body/x",
                "b",
                &[("x-kubeclaw-token", token.clone())],
            ),
            "s-body",
            "denied",
        ),
        (
            request("CONNECT", "", "db.t.test:5432", &[]),
            "t-db",
            "unauthenticated",
        ),
    ];
    for (req, entry, outcome) in denied {
        let before = counts(entry, outcome);
        let resp = svc
            .check(tonic::Request::new(req))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.status.as_ref().unwrap().code, 7, "{entry} {outcome}");
        let after = counts(entry, outcome);
        assert_eq!(
            (after.0 - before.0, after.1 - before.1),
            (1, 1),
            "{entry} {outcome}"
        );
    }

    // An allowed Check records nothing here (the access log counts it).
    let before = counts("s-hdr", "ok");
    let resp = svc
        .check(tonic::Request::new(request(
            "GET",
            "/s-hdr/x",
            "b",
            &[("x-kubeclaw-token", token)],
        )))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.status.as_ref().unwrap().code, 0);
    assert_eq!(counts("s-hdr", "ok"), before);

    // The capped CONNECT 503: eight tunnels held by the book, the ninth is refused under the chosen entry.
    for _ in 0..8 {
        let r = request(
            "CONNECT",
            "",
            "db.t.test:5432",
            &[("x-kubeclaw-token", tunnel.clone())],
        );
        let resp = svc
            .check(tonic::Request::new(r))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.status.as_ref().unwrap().code, 0);
    }
    assert_eq!(book.open_count(), 8);
    let before = counts("t-db", "error");
    let r = request(
        "CONNECT",
        "",
        "db.t.test:5432",
        &[("x-kubeclaw-token", tunnel)],
    );
    let resp = svc
        .check(tonic::Request::new(r))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.status.as_ref().unwrap().code, 7);
    let after = counts("t-db", "error");
    assert_eq!((after.0 - before.0, after.1 - before.1), (1, 1));
}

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

fn counter(family: &str, labels: &str) -> u64 {
    let want = format!("{family}{{{labels}}} ");
    kubeclaw_broker::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix(&want))
        .and_then(|v| v.trim().parse().ok())
        .unwrap()
}

/// A Job token refused by the gate is answered on the Envoy plane exactly as on the Rust plane (status, text, and the
/// `Retry-After` of the two 503 answers), counted under its reason, and never touches a tunnel that is already open.
#[tokio::test(start_paused = true)]
async fn job_token_refusals_through_the_envoy_decision() {
    let _serial = SERIAL.lock().await;
    let entries = vec![
        serde_json::json!({"id": "s-hdr", "host": "api.test", "port": 443, "position": "header",
            "base_url_envs": {}, "credential_ref": {"kind": "Secret", "name": "s", "key": "k"}}),
        serde_json::json!({"id": "t-db", "tunnel_host": "db.t.test", "tunnel_port": 5432}),
        serde_json::json!({"id": "p-pub", "public": {"hosts": ["api.pub.test"], "ports": [443], "allow_private_cidrs": []}}),
    ];
    let catalog = Catalog::from_json(&serde_json::json!({ "entries": entries })).unwrap();
    let ring = KeyRing::generate("k1");
    let creds = |ids: &[&str]| {
        ids.iter()
            .map(|c| CredentialId((*c).to_string()))
            .collect::<Vec<_>>()
    };
    let job_token = |n: u128| {
        ring.mint_job_with_services(
            uuid::Uuid::from_u128(n),
            "user:m",
            &creds(&["s-hdr", "p-pub"]),
            "",
            &[],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap()
    };
    let tunnel = ring
        .mint_tunnel(
            "job-1",
            "user:m",
            &creds(&["t-db"]),
            Duration::from_secs(60),
        )
        .unwrap();
    // (registry answer, mode, peer ip, reason, status, text, retry-after)
    type Case = (
        Fetch,
        BindingMode,
        &'static str,
        &'static str,
        u32,
        &'static str,
        bool,
    );
    let cases: Vec<Case> = vec![
        (
            Fetch::Ended,
            BindingMode::Audit,
            "10.1.2.3",
            "job_ended",
            403,
            "this token belongs to a job that has ended",
            false,
        ),
        (
            Fetch::NotFound,
            BindingMode::Audit,
            "10.1.2.3",
            "job_unknown",
            403,
            "this token belongs to a job the platform does not know",
            false,
        ),
        (
            Fetch::Live(Some("10.1.2.3".parse().unwrap())),
            BindingMode::Enforce,
            "10.9.9.9",
            "peer_mismatch",
            403,
            "this token cannot be used from this pod",
            false,
        ),
        (
            Fetch::Live(None),
            BindingMode::Enforce,
            "10.1.2.3",
            "peer_unregistered",
            503,
            "this job's pod is not registered yet; retry",
            true,
        ),
        (
            Fetch::Unavailable,
            BindingMode::Audit,
            "10.1.2.3",
            "registry_unavailable",
            503,
            "the job registry is unavailable; retry",
            true,
        ),
    ];
    for (n, (answer, mode, from, reason, status, text, retry)) in cases.into_iter().enumerate() {
        let registry = JobRegistry::new(Arc::new(FixedRegistry(answer)), Duration::from_secs(60));
        let state = testkit::with_gate(
            testkit::state_with_ranges(
                catalog.entries.clone(),
                &["10.96.0.0/12".parse().unwrap()],
                ring.clone(),
                Arc::new(Fixed),
                Arc::new(Store),
            ),
            JobGate::new(Some(Arc::new(registry)), mode),
        );
        let book = Arc::new(SlotBook::new(Instant::now, Duration::from_secs(600)));
        let svc = AuthzService::new(state, book.clone());
        let source = |req: CheckRequest| {
            use kubeclaw_broker::envoy::api::envoy::config::core::v3::{
                address::Address as Kind, socket_address::PortSpecifier, Address, SocketAddress,
            };
            use kubeclaw_broker::envoy::api::envoy::service::auth::v3::attribute_context::Peer;
            let mut req = req;
            req.attributes.as_mut().unwrap().source = Some(Peer {
                address: Some(Address {
                    address: Some(Kind::SocketAddress(SocketAddress {
                        address: from.into(),
                        port_specifier: Some(PortSpecifier::PortValue(40_000)),
                        ..Default::default()
                    })),
                }),
                ..Default::default()
            });
            req
        };
        // An already open tunnel (a tunnel token is never a Job token).
        let open = svc
            .check(tonic::Request::new(source(request(
                "CONNECT",
                "",
                "db.t.test:5432",
                &[("x-kubeclaw-token", tunnel.clone())],
            ))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(open.status.as_ref().unwrap().code, 0, "{reason}");
        assert_eq!(book.open_count(), 1);
        let token = job_token(0xf000 + n as u128);
        let before = counter(
            "kubeclaw_broker_job_token_refused_total",
            &format!("reason=\"{reason}\""),
        );
        for (plane, req) in [
            (
                "path",
                request(
                    "GET",
                    "/s-hdr/x",
                    "b",
                    &[("x-kubeclaw-token", token.clone())],
                ),
            ),
            (
                "connect",
                request(
                    "CONNECT",
                    "",
                    "api.pub.test:443",
                    &[("x-kubeclaw-token", token.clone())],
                ),
            ),
        ] {
            let resp = svc
                .check(tonic::Request::new(source(req)))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(resp.status.as_ref().unwrap().code, 7, "{plane} {reason}");
            let Some(kubeclaw_broker::envoy::api::envoy::service::auth::v3::check_response::HttpResponse::DeniedResponse(d)) =
                resp.http_response.as_ref()
            else {
                panic!("{plane} {reason}: not a denied response");
            };
            assert_eq!(
                d.status.as_ref().unwrap().code,
                status as i32,
                "{plane} {reason}"
            );
            // A CONNECT answer has no body; a path answer says why.
            let want_body = if plane == "connect" { "" } else { text };
            assert_eq!(d.body, want_body, "{plane} {reason}");
            let retry_after: Vec<_> = d
                .headers
                .iter()
                .filter_map(|h| h.header.as_ref())
                .filter(|h| h.key.eq_ignore_ascii_case("retry-after"))
                .map(|h| String::from_utf8_lossy(&h.raw_value).to_string() + &h.value)
                .collect();
            assert_eq!(
                retry_after,
                if retry { vec!["1".to_string()] } else { vec![] },
                "{plane} {reason}"
            );
        }
        let after = counter(
            "kubeclaw_broker_job_token_refused_total",
            &format!("reason=\"{reason}\""),
        );
        assert_eq!(after - before, 2, "{reason}");
        // The tunnel that was already open is still open, and the refusals took no slot.
        assert_eq!(book.open_count(), 1, "{reason}");
    }
}
