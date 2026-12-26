//! The dynamic-service route `/s/<uuid>`: per-user descriptors carried in the token, managed secrets, boundary policy.

use std::net::{IpAddr, Ipv4Addr};

use base64::Engine;
use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use kubeclaw_broker::{Claims, HostBinding, ServicePosition, SvcDescriptor, TYP_BROKER};
use uuid::Uuid;

use crate::client::{send, RawReq, RawResp};
use crate::fixtures::{descriptor, dynamic_policy, local_ip, managed_locator, Fixtures, Pki};
use crate::plane::{DataPlane, PlaneHandle};
use crate::runner::{Area, Case, Scope};
use crate::upstream::{closed_port, spawn_tls, Reply, Seen, Upstream};

macro_rules! case {
    ($name:ident) => {
        Case {
            name: stringify!($name),
            area: Area::Dynamic,
            scope: Scope::All,
            run: |p| $name(p).boxed(),
        }
    };
}

pub fn cases() -> Vec<Case> {
    vec![
        case!(dynamic_bearer_stamped_and_prefix_joined),
        case!(dynamic_positions_stamped),
        case!(dynamic_body_positions_stamped),
        case!(dynamic_token_errors),
        case!(dynamic_owner_mismatch_service_not_authorized),
        case!(dynamic_secret_errors_are_coded_json),
        case!(dynamic_destination_denied_coded),
        case!(dynamic_traversal_and_backslash_400),
        case!(dynamic_redirect_not_followed_and_dead_upstream_502),
        case!(dynamic_without_service_policy),
        case!(dynamic_today_without_policy_403_not_404),
    ]
}

pub(super) const HOST: &str = "api.acme.test";
const KEY: &str = "sk-user-key";

/// A TLS upstream for `api.acme.test`, one user-owned service pointing at it, its managed secret bound to the right
/// host and port, DNS to this host, and a token naming the service.
pub(super) struct Setup {
    pub(super) up: Upstream,
    pub(super) fx: Fixtures,
    pub(super) owner: Uuid,
    pub(super) svc: Uuid,
    pub(super) desc: SvcDescriptor,
    pub(super) token: String,
}

fn local() -> IpAddr {
    IpAddr::V4(local_ip())
}

fn binding(host: &str, port: u16) -> Option<HostBinding> {
    Some(HostBinding {
        host: host.to_string(),
        port,
    })
}

pub(super) async fn setup(reply: Reply, position: ServicePosition, prefix: &str) -> Setup {
    let pki = Pki::new(&[HOST], &[]);
    let up = spawn_tls(reply, &pki).await;
    let mut fx = Fixtures::new();
    fx.ca_pem = Some(pki.ca_pem.clone());
    fx.resolver.set(HOST, &[local()]);
    fx.service_policy = Some(dynamic_policy(up.port()));
    let owner = Uuid::new_v4();
    let svc = Uuid::new_v4();
    let mut desc = descriptor(owner, svc, HOST, up.port(), position);
    desc.path_prefix = prefix.to_string();
    fx.secrets
        .put_managed(managed_locator(owner, svc), KEY, binding(HOST, up.port()));
    let token = fx.user_token(owner, std::slice::from_ref(&desc), "turn-1");
    Setup {
        up,
        fx,
        owner,
        svc,
        desc,
        token,
    }
}

/// One TLS upstream and one user token carrying one service per position (all owned by one user, one managed
/// secret each), added to `fx`: the upstream, the token and the `(position, service id)` pairs.
pub(super) async fn setup_many(
    fx: &mut Fixtures,
    positions: &[ServicePosition],
) -> (Upstream, String, Vec<(ServicePosition, Uuid)>) {
    let pki = Pki::new(&[HOST], &[]);
    let up = spawn_tls(Reply::Ok, &pki).await;
    fx.ca_pem = Some(pki.ca_pem.clone());
    fx.resolver.set(HOST, &[local()]);
    fx.service_policy = Some(dynamic_policy(up.port()));
    let owner = Uuid::new_v4();
    let mut descs = Vec::new();
    let mut services = Vec::new();
    for position in positions {
        let svc = Uuid::new_v4();
        descs.push(descriptor(owner, svc, HOST, up.port(), position.clone()));
        fx.secrets
            .put_managed(managed_locator(owner, svc), KEY, binding(HOST, up.port()));
        services.push((position.clone(), svc));
    }
    let token = fx.user_token(owner, &descs, "turn-1");
    (up, token, services)
}

fn get(svc: Uuid, tail: &str, token: &str) -> RawReq {
    RawReq::get(&format!("/s/{svc}{tail}")).token(token)
}

fn header_values<'a>(seen: &'a Seen, name: &str) -> Vec<&'a str> {
    seen.headers
        .iter()
        .filter(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
        .collect()
}

async fn start(plane: &dyn DataPlane, fx: Fixtures) -> PlaneHandle {
    plane.start(fx).await.expect("plane starts")
}

async fn ok(handle: &PlaneHandle, req: RawReq) -> RawResp {
    let resp = send(handle.workload, req).await.expect("response");
    assert_eq!(resp.status, 200, "{}", resp.text());
    resp
}

fn coded(resp: &RawResp, status: u16, error: &str, code: &str) {
    assert_eq!(resp.status, status, "{}", resp.text());
    let v: serde_json::Value = serde_json::from_slice(&resp.body).expect("coded JSON body");
    assert_eq!(v["error"], error, "{v}");
    assert_eq!(v["code"], code, "{v}");
    assert_eq!(
        v.as_object().map(|o| o.len()),
        Some(2),
        "unexpected members: {v}"
    );
    assert_eq!(
        resp.header("content-type"),
        Some(CODED_CONTENT_TYPE),
        "{:?}",
        resp.headers
    );
}

/// As observed on today's broker (axum `Json`).
const CODED_CONTENT_TYPE: &str = "application/json";

/// The caller's `Authorization` is replaced by `Bearer <secret>`, the descriptor's `Host` replaces the caller's, the
/// prefix is joined in front of the path and the query is kept.
fn dynamic_bearer_stamped_and_prefix_joined(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = setup(Reply::Ok, ServicePosition::Bearer, "/api").await;
        let handle = start(plane, s.fx).await;
        let req = get(s.svc, "/v1/x?y=1", &s.token)
            .header("authorization", "Bearer attacker")
            .header("host", "evil.example");
        let resp = ok(&handle, req).await;
        assert_eq!(resp.text(), "up-ok");
        let seen = s.up.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].target, "/api/v1/x?y=1");
        assert_eq!(
            header_values(&seen[0], "authorization"),
            vec![format!("Bearer {KEY}")]
        );
        assert_eq!(
            header_values(&seen[0], "host"),
            vec![format!("{HOST}:{}", s.up.port())]
        );
        assert!(header_values(&seen[0], "x-kubeclaw-token").is_empty());
    }
    .boxed()
}

fn basic_value() -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("bob:{KEY}"))
    )
}

/// One position at a time: the request that exercises it, and the assertion on what the upstream saw.
fn check_position(position: &ServicePosition, seen: &Seen) {
    match position {
        ServicePosition::Header { name } => {
            assert_eq!(header_values(seen, &name.to_lowercase()), vec![KEY]);
        }
        ServicePosition::Basic { .. } => {
            assert_eq!(header_values(seen, "authorization"), vec![basic_value()]);
        }
        ServicePosition::Body { .. } => {
            let body = String::from_utf8_lossy(&seen.body).to_string();
            assert!(body.contains(&format!("token={KEY}")), "{body}");
            assert!(body.contains("q=1"), "{body}");
            assert!(!body.contains("attacker"), "{body}");
        }
        ServicePosition::Query { .. } => {
            assert!(seen.target.contains(&format!("k={KEY}")), "{}", seen.target);
            assert!(seen.target.contains("keep=1"), "{}", seen.target);
            assert!(!seen.target.contains("attacker"), "{}", seen.target);
        }
        ServicePosition::JsonBody { .. } => {
            let v: serde_json::Value = serde_json::from_slice(&seen.body).expect("JSON body");
            assert_eq!(v["api_key"], KEY, "{v}");
            assert_eq!(v["keep"], 1, "{v}");
        }
        ServicePosition::Bearer => unreachable!("covered by its own case"),
    }
}

pub(super) fn position_request(position: &ServicePosition, svc: Uuid, token: &str) -> RawReq {
    match position {
        ServicePosition::Header { name } => get(svc, "/x", token).header(name, "attacker"),
        ServicePosition::Basic { .. } => {
            get(svc, "/x", token).header("authorization", "Basic YXR0YWNrZXI6eA==")
        }
        ServicePosition::Body { .. } => get(svc, "/x", token)
            .method("POST")
            .header("content-type", "application/x-www-form-urlencoded")
            .body("token=attacker&q=1"),
        ServicePosition::Query { .. } => get(svc, "/x?keep=1&k=attacker", token),
        ServicePosition::JsonBody { .. } => get(svc, "/x", token)
            .method("POST")
            .header("content-type", "application/json")
            .body(r#"{"api_key":"attacker","keep":1}"#),
        ServicePosition::Bearer => unreachable!("covered by its own case"),
    }
}

/// One position of one service: the managed secret is stamped and the caller's own value of the slot displaced.
async fn assert_position_stamped(plane: &dyn DataPlane, position: ServicePosition) {
    let s = setup(Reply::Ok, position.clone(), "").await;
    let handle = start(plane, s.fx).await;
    ok(&handle, position_request(&position, s.svc, &s.token)).await;
    let seen = s.up.seen();
    assert_eq!(seen.len(), 1, "{position:?}");
    check_position(&position, &seen[0]);
    assert!(header_values(&seen[0], "x-kubeclaw-token").is_empty());
}

/// The header, basic and query credential positions stamp the managed secret and displace the caller's own value of
/// the same slot. (The body positions are `dynamic_body_positions_stamped`.)
fn dynamic_positions_stamped(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let positions = [
            ServicePosition::Header {
                name: "X-Svc-Key".to_string(),
            },
            ServicePosition::Basic {
                username: "bob".to_string(),
            },
            ServicePosition::Query {
                param: "k".to_string(),
            },
        ];
        for position in positions {
            assert_position_stamped(plane, position).await;
        }
    }
    .boxed()
}

/// The positions that read or rewrite the request body: stamped the same way on the Rust plane (allow-listed on Envoy,
/// which refuses them 403 `unsupported_position`: `envoy_unsupported_positions_are_refused_untouched`).
fn dynamic_body_positions_stamped(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let positions = [
            ServicePosition::Body {
                field: "token".to_string(),
            },
            ServicePosition::JsonBody {
                field: "api_key".to_string(),
            },
        ];
        for position in positions {
            assert_position_stamped(plane, position).await;
        }
    }
    .boxed()
}

/// No token, a token that is not one, and a valid token that does not carry this service.
fn dynamic_token_errors(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = setup(Reply::Ok, ServicePosition::Bearer, "").await;
        let other = descriptor(
            s.owner,
            Uuid::new_v4(),
            HOST,
            s.up.port(),
            ServicePosition::Bearer,
        );
        let unrelated = s.fx.user_token(s.owner, &[other], "turn-1");
        let handle = start(plane, s.fx).await;
        ok(&handle, get(s.svc, "/x", &s.token)).await;
        let resp = send(handle.workload, RawReq::get(&format!("/s/{}/x", s.svc)))
            .await
            .expect("response");
        assert_eq!(resp.status, 401, "{}", resp.text());
        assert_eq!(resp.text(), "missing capability token");
        let resp = send(handle.workload, get(s.svc, "/x", "garbage"))
            .await
            .expect("response");
        assert_eq!(resp.status, 401, "{}", resp.text());
        assert_eq!(resp.text(), "invalid token");
        let resp = send(handle.workload, get(s.svc, "/x", &unrelated))
            .await
            .expect("response");
        assert_eq!(resp.status, 403, "{}", resp.text());
        assert_eq!(resp.text(), "service not authorized");
        assert_eq!(s.up.hits(), 1, "a refused request reached the upstream");
    }
    .boxed()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A token whose `pri` is not the descriptor's `owner` (which the mint refuses, so it is signed unchecked) is refused
/// before the secret store is read; the honest token for the same service is served.
fn dynamic_owner_mismatch_service_not_authorized(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = setup(Reply::Ok, ServicePosition::Bearer, "").await;
        let stranger = Uuid::new_v4();
        let forged =
            s.fx.keyring
                .sign_claims_unchecked_for_tests(&Claims {
                    tsc: None,
                    sub: stranger.to_string(),
                    workload: "job-1".to_string(),
                    creds: vec![],
                    exp: now_secs() + 60,
                    typ: TYP_BROKER.to_string(),
                    pri: stranger.to_string(),
                    svc: vec![s.desc.clone()],
                    svc_exp: now_secs() + 60,
                    tid: "turn-forged".to_string(),
                    jid: String::new(),
                })
                .expect("signed");
        let secrets = s.fx.secrets.clone();
        let handle = start(plane, s.fx).await;
        let resp = send(handle.workload, get(s.svc, "/x", &forged))
            .await
            .expect("response");
        assert_eq!(resp.status, 403, "{}", resp.text());
        assert_eq!(resp.text(), "service not authorized");
        assert_eq!(secrets.reads(), 0, "the store was read for a foreign owner");
        assert_eq!(s.up.hits(), 0);
        ok(&handle, get(s.svc, "/x", &s.token)).await;
        assert_eq!(s.up.hits(), 1);
    }
    .boxed()
}

/// Secret store failures are coded JSON (`{"error","code"}`), each caught before any dial.
fn dynamic_secret_errors_are_coded_json(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = setup(Reply::Ok, ServicePosition::Bearer, "").await;
        let secretless = descriptor(
            s.owner,
            Uuid::new_v4(),
            HOST,
            s.up.port(),
            ServicePosition::Bearer,
        );
        let token =
            s.fx.user_token(s.owner, &[s.desc.clone(), secretless.clone()], "turn-1");
        let secrets = s.fx.secrets.clone();
        let handle = start(plane, s.fx).await;
        ok(&handle, get(s.svc, "/x", &token)).await;
        assert_eq!(s.up.hits(), 1);

        let resp = send(handle.workload, get(secretless.id, "/x", &token))
            .await
            .expect("response");
        coded(&resp, 424, "secret missing", "secret_missing");

        secrets.set_unavailable(true);
        let resp = send(handle.workload, get(s.svc, "/x", &token))
            .await
            .expect("response");
        coded(
            &resp,
            503,
            "secret store unavailable",
            "secret_store_unavailable",
        );
        secrets.set_unavailable(false);

        secrets.put_managed(
            managed_locator(s.owner, s.svc),
            KEY,
            binding("other.acme.test", s.up.port()),
        );
        let resp = send(handle.workload, get(s.svc, "/x", &token))
            .await
            .expect("response");
        coded(&resp, 403, "secret binding mismatch", "binding_mismatch");
        assert_eq!(s.up.hits(), 1, "a secret failure reached the upstream");
    }
    .boxed()
}

const DENIED_CODE: (&str, &str) = ("destination not allowed", "destination_denied");

/// A name that resolves to loopback, and an IP-literal host, are refused as coded JSON without a dial.
fn dynamic_destination_denied_coded(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = setup(Reply::Ok, ServicePosition::Bearer, "").await;
        let literal = descriptor(
            s.owner,
            Uuid::new_v4(),
            &local_ip().to_string(),
            s.up.port(),
            ServicePosition::Bearer,
        );
        s.fx.secrets.put_managed(
            managed_locator(s.owner, literal.id),
            KEY,
            binding(&local_ip().to_string(), s.up.port()),
        );
        let token =
            s.fx.user_token(s.owner, &[s.desc.clone(), literal.clone()], "turn-1");
        let resolver = s.fx.resolver.clone();
        let handle = start(plane, s.fx).await;
        ok(&handle, get(s.svc, "/x", &token)).await;
        assert_eq!(s.up.hits(), 1);

        resolver.set(HOST, &[IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        let resp = send(handle.workload, get(s.svc, "/x", &token))
            .await
            .expect("response");
        coded(&resp, 403, DENIED_CODE.0, DENIED_CODE.1);
        let resp = send(handle.workload, get(literal.id, "/x", &token))
            .await
            .expect("response");
        coded(&resp, 403, DENIED_CODE.0, DENIED_CODE.1);
        assert_eq!(s.up.hits(), 1, "a denied destination was dialled");
    }
    .boxed()
}

/// A dot segment, an encoded slash that would form one, and a backslash in the forwarded path are refused before the
/// secret store is read or anything is dialled.
fn dynamic_traversal_and_backslash_400(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = setup(Reply::Ok, ServicePosition::Bearer, "").await;
        let secrets = s.fx.secrets.clone();
        let handle = start(plane, s.fx).await;
        ok(&handle, get(s.svc, "/a/b", &s.token)).await;
        let reads = secrets.reads();
        for tail in ["/a/../b", "/a%2F..%2Fb", "/a\\b"] {
            let resp = send(handle.workload, get(s.svc, tail, &s.token))
                .await
                .expect("response");
            assert_eq!(resp.status, 400, "{tail}: {}", resp.text());
            assert_eq!(resp.text(), "path traversal is not allowed", "{tail}");
        }
        assert_eq!(s.up.hits(), 1, "a traversal path reached the upstream");
        assert_eq!(secrets.reads(), reads, "the store was read for a bad path");
    }
    .boxed()
}

/// A 302 is relayed with its `location` and not followed; a service whose port nothing listens on is a 502.
fn dynamic_redirect_not_followed_and_dead_upstream_502(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let target = "https://elsewhere.acme.test/x";
        let mut s = setup(Reply::Redirect(target), ServicePosition::Bearer, "").await;
        let dead_port = closed_port();
        let dead = descriptor(
            s.owner,
            Uuid::new_v4(),
            HOST,
            dead_port,
            ServicePosition::Bearer,
        );
        s.fx.secrets.put_managed(
            managed_locator(s.owner, dead.id),
            KEY,
            binding(HOST, dead_port),
        );
        s.fx.service_policy.as_mut().unwrap().ports.push(dead_port);
        let token =
            s.fx.user_token(s.owner, &[s.desc.clone(), dead.clone()], "turn-1");
        let handle = start(plane, s.fx).await;
        let resp = send(handle.workload, get(s.svc, "/x", &token))
            .await
            .expect("response");
        assert_eq!(resp.status, 302, "{}", resp.text());
        assert_eq!(resp.header("location"), Some(target));
        assert_eq!(s.up.hits(), 1, "the redirect was followed");
        let resp = send(handle.workload, get(dead.id, "/x", &token))
            .await
            .expect("response");
        assert_eq!(resp.status, 502, "{}", resp.text());
        assert_eq!(resp.text(), "upstream request failed");
    }
    .boxed()
}

/// A plane configured with no service policy refuses user services. The same token is served by a plane that has one.
fn dynamic_without_service_policy(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let control = setup(Reply::Ok, ServicePosition::Bearer, "").await;
        let handle = start(plane, control.fx).await;
        ok(&handle, get(control.svc, "/x", &control.token)).await;
        let mut s = setup(Reply::Ok, ServicePosition::Bearer, "").await;
        s.fx.service_policy = None;
        let handle = start(plane, s.fx).await;
        let resp = send(handle.workload, get(s.svc, "/x", &s.token))
            .await
            .expect("response");
        // The exact refusal status and body are `dynamic_today_without_policy_403_not_404`.
        assert!(resp.status >= 400, "{}", resp.text());
        assert_eq!(s.up.hits(), 0, "a service was served without a policy");
    }
    .boxed()
}

/// SPEC-DELTA pin: with no service policy the refusal is 403 `service not authorized`.
fn dynamic_today_without_policy_403_not_404(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let control = setup(Reply::Ok, ServicePosition::Bearer, "").await;
        let handle = start(plane, control.fx).await;
        ok(&handle, get(control.svc, "/x", &control.token)).await;
        let mut s = setup(Reply::Ok, ServicePosition::Bearer, "").await;
        s.fx.service_policy = None;
        let handle = start(plane, s.fx).await;
        let resp = send(handle.workload, get(s.svc, "/x", &s.token))
            .await
            .expect("response");
        // SPEC-DELTA: spec assumed 404 `no catalog entry for this path`; today 403 `service not authorized`
        assert_eq!(resp.status, 403, "{}", resp.text());
        assert_eq!(resp.text(), "service not authorized");
        assert_eq!(s.up.hits(), 0, "a service was served without a policy");
    }
    .boxed()
}
