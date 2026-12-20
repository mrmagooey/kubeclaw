//! What the upstream sees: request-target forms, the exact header set, internal-looking client headers, the strips on
//! the public and dynamic routes, and routes that are not authorised proxy requests.

use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use kubeclaw_broker::{CredentialPosition, ServicePosition};
use uuid::Uuid;

use crate::client::{send, RawReq, RawResp};
use crate::fixtures::{
    descriptor, dynamic_policy, host_entry, local_ip, managed_locator, public_entry, slug,
    Fixtures, Pki,
};
use crate::plane::DataPlane;
use crate::runner::{Area, Case, Scope};
use crate::upstream::{spawn_http, spawn_tls, Reply, Seen, Upstream};

macro_rules! case {
    ($name:ident) => {
        Case {
            name: stringify!($name),
            area: Area::Headers,
            scope: Scope::All,
            run: |p| $name(p).boxed(),
        }
    };
}

pub fn cases() -> Vec<Case> {
    vec![
        case!(headers_path_forms_reach_upstream_byte_identical),
        case!(headers_upstream_sees_exact_set),
        case!(headers_client_sent_internal_headers_no_effect),
        case!(headers_public_and_dynamic_strip_set),
        case!(headers_client_routing_headers_stripped),
        case!(headers_routing_headers_stripped_on_public_and_dynamic),
        case!(headers_non_authz_routes_not_steerable),
        case!(headers_today_dot_segment_removed),
        case!(headers_today_static_proxy_authorization_forwarded),
        case!(headers_today_dynamic_proxy_authorization_forwarded),
        case!(headers_today_verify_unknown_entry_401),
        case!(headers_verify_lookalike_paths_are_ordinary_requests),
    ]
}

/// The header names (lower-case, wire order) a static `Host` entry's upstream receives for the request of
/// `headers_upstream_sees_exact_set`, measured on the Rust plane.
///
/// Only `host` comes from reqwest (the destination authority); reqwest adds no `accept-encoding` and no `accept` when
/// the client sent one (it adds `accept: */*` only when absent, as the dynamic route shows). Every other name is the
/// client's (`cookie`, `x-forwarded-for`, `x-api-key`, `accept`, `user-agent`, `content-type`)
/// or the stamped `authorization`. The order on the wire is not stable, so the case compares sorted names.
///
/// The request of the case sends no `proxy-authorization` (see `headers_today_static_proxy_authorization_forwarded`).
pub const EXPECTED_STATIC_UPSTREAM_HEADERS: &[&str] = &[
    "cookie",
    "x-forwarded-for",
    "x-api-key",
    "accept",
    "user-agent",
    "content-type",
    "host",
    "authorization",
];

const SECRET: &str = "s3cret-hdr";

fn entry_id(case: &str) -> String {
    format!("up-{}", slug(case))
}

fn names(seen: &Seen) -> Vec<&str> {
    seen.headers.iter().map(|(k, _)| k.as_str()).collect()
}

fn values<'a>(seen: &'a Seen, name: &str) -> Vec<&'a str> {
    seen.headers
        .iter()
        .filter(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
        .collect()
}

/// One `Host` entry stamping `SECRET` as a bearer header, its upstream and a token naming it.
async fn one(id: &str) -> (Upstream, Fixtures, String) {
    let up = spawn_http(Reply::Ok).await;
    let mut fx = Fixtures::new();
    fx.secrets.put_file("up-secret", "token", SECRET);
    fx.entries.push(host_entry(
        id,
        &up,
        Some("up-secret"),
        CredentialPosition::Header,
    ));
    let token = fx.token("job-1", "user:alice", &[id]);
    (up, fx, token)
}

/// Double slashes, encoded slashes, double encoding, a trailing slash and the query reach the upstream byte for byte;
/// every form is accepted today. (Dot-segment removal is `headers_today_dot_segment_removed`.)
fn headers_path_forms_reach_upstream_byte_identical(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("headers_path_forms_reach_upstream_byte_identical");
        let (up, fx, token) = one(&id).await;
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let control = send(w, RawReq::get(&format!("/{id}/plain")).token(&token))
            .await
            .expect("response");
        assert_eq!(control.status, 200, "control: {}", control.text());
        assert_eq!(up.seen()[0].target, "/plain");
        // (raw tail, tail the upstream sees): today every form is accepted (200) and reaches the upstream.
        let tails = [
            ("/a//b", "/a//b"),
            ("/a%2Fb", "/a%2Fb"),
            ("/a%2fb", "/a%2fb"),
            ("/a%252Fb", "/a%252Fb"),
            ("/a/b/", "/a/b/"),
            ("/a?x=%2F&y=a+b", "/a?x=%2F&y=a+b"),
        ];
        for (tail, want) in tails {
            let before = up.hits();
            let r = send(w, RawReq::get(&format!("/{id}{tail}")).token(&token))
                .await
                .expect("response");
            assert_eq!(r.status, 200, "{tail}: {}", r.text());
            assert_eq!(up.hits(), before + 1, "{tail}: not dialled exactly once");
            let seen = up.seen();
            let got = &seen.last().expect("seen").target;
            assert_eq!(got, want, "{tail}: the upstream saw {got}");
        }
    }
    .boxed()
}

/// The upstream's header names, in order, are exactly the measured list.
fn headers_upstream_sees_exact_set(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("headers_upstream_sees_exact_set");
        let (up, fx, token) = one(&id).await;
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let req = RawReq::get(&format!("/{id}/x"))
            .header("cookie", "sid=1")
            .header("x-forwarded-for", "1.2.3.4")
            .header("x-api-key", "k")
            .header("accept", "text/plain")
            .header("user-agent", "conformance/1")
            .header("content-type", "application/json")
            .header("Host", "evil.example")
            .header("authorization", "Bearer c")
            .token(&token);
        let r = send(w, req).await.expect("response");
        assert_eq!(r.status, 200, "{}", r.text());
        let seen = &up.seen()[0];
        let mut got = names(seen);
        let mut want = EXPECTED_STATIC_UPSTREAM_HEADERS.to_vec();
        got.sort_unstable();
        want.sort_unstable();
        assert_eq!(got, want, "upstream saw {:?}", seen.headers);
        assert_eq!(
            values(seen, "host"),
            vec![format!("{}:{}", local_ip(), up.port())]
        );
        assert_eq!(
            values(seen, "authorization"),
            vec![format!("Bearer {SECRET}")]
        );
        assert_eq!(values(seen, "cookie"), vec!["sid=1"]);
        assert_eq!(values(seen, "x-forwarded-for"), vec!["1.2.3.4"]);
        assert_eq!(values(seen, "x-api-key"), vec!["k"]);
        for absent in [
            "via",
            "x-forwarded-host",
            "x-forwarded-proto",
            "x-kubeclaw-token",
        ] {
            assert!(
                values(seen, absent).is_empty(),
                "{absent} reached the upstream"
            );
        }
    }
    .boxed()
}

/// Client-supplied `x-kubeclaw-*` and `x-envoy-*` headers steer nothing: the request reaches the entry's own upstream
/// and the one an `x-envoy-original-dst-host` names is never contacted.
fn headers_client_sent_internal_headers_no_effect(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("headers_client_sent_internal_headers_no_effect");
        let (up, fx, token) = one(&id).await;
        let decoy = spawn_http(Reply::Ok).await;
        let decoy_addr = format!("{}:{}", local_ip(), decoy.port());
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let control = send(w, RawReq::get(&format!("/{id}/x")).token(&token))
            .await
            .expect("response");
        assert_eq!(control.status, 200, "control: {}", control.text());
        let req = RawReq::get(&format!("/{id}/x"))
            .token(&token)
            .header("x-kubeclaw-cluster", "other")
            .header("x-envoy-original-dst-host", &decoy_addr)
            .header("x-kubeclaw-slot", "x")
            .header("x-request-id", "abc")
            .header("x-envoy-foo", "1")
            .header("x-kubeclaw-anything", "1");
        let r = send(w, req).await.expect("response");
        assert_eq!(r.status, 200, "{}", r.text());
        assert_eq!(
            up.hits(),
            2,
            "the request did not reach the entry's upstream"
        );
        assert_eq!(decoy.hits(), 0, "a client header steered the request");
        // Whether such headers reach the upstream is `headers_client_routing_headers_stripped`.
    }
    .boxed()
}

/// R10: client `x-envoy-*`, `x-kubeclaw-cluster` and `x-kubeclaw-slot` never reach the upstream; other
/// `x-kubeclaw-*` headers and `x-request-id` do.
fn headers_client_routing_headers_stripped(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("headers_client_routing_headers_stripped");
        let (up, fx, token) = one(&id).await;
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let control = send(w, RawReq::get(&format!("/{id}/x")).token(&token))
            .await
            .expect("response");
        assert_eq!(control.status, 200, "control: {}", control.text());
        let req = RawReq::get(&format!("/{id}/x"))
            .token(&token)
            .header("x-kubeclaw-cluster", "other")
            .header("x-envoy-original-dst-host", "127.0.0.1:1")
            .header("x-kubeclaw-slot", "x")
            .header("x-request-id", "abc")
            .header("x-envoy-foo", "1")
            .header("x-kubeclaw-anything", "1");
        let r = send(w, req).await.expect("response");
        assert_eq!(r.status, 200, "{}", r.text());
        let seen = &up.seen()[1];
        for name in [
            "x-kubeclaw-cluster",
            "x-envoy-original-dst-host",
            "x-kubeclaw-slot",
            "x-envoy-foo",
        ] {
            assert_eq!(
                values(seen, name),
                Vec::<&str>::new(),
                "{name}: {:?}",
                seen.headers
            );
        }
        assert_eq!(
            values(seen, "x-kubeclaw-anything"),
            vec!["1"],
            "{:?}",
            seen.headers
        );
        assert_eq!(
            values(seen, "x-request-id"),
            vec!["abc"],
            "{:?}",
            seen.headers
        );
    }
    .boxed()
}

const CALLER_HEADERS: [(&str, &str); 5] = [
    ("proxy-authorization", "Basic Y2FsbGVy"),
    ("authorization", "Bearer caller"),
    ("x-kubeclaw-token", "placeholder"),
    ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
    ("x-keep", "1"),
];

fn with_caller_headers(mut req: RawReq, token: &str) -> RawReq {
    for (k, v) in CALLER_HEADERS {
        let v = if k == "x-kubeclaw-token" { token } else { v };
        req = req.header(k, v);
    }
    req
}

/// `passes` survive once; `ignore` is not asserted (a pinned delta); every other caller header is gone but `x-keep`.
fn assert_only_keep(seen: &Seen, route: &str, passes: &[&str], ignore: &[&str]) {
    for (k, _) in CALLER_HEADERS {
        if ignore.contains(&k) {
            continue;
        }
        let n = values(seen, k).len();
        assert_eq!(
            n,
            usize::from(k == "x-keep" || passes.contains(&k)),
            "{route}: {k} x{n}: {:?}",
            seen.headers
        );
    }
}

/// On the public path form and `/s/<uuid>` only `x-keep` of the caller's five survives (plus the dynamic stamp).
fn headers_public_and_dynamic_strip_set(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let pki = Pki::new(&["api.pub.test", "api.acme.test"], &[]);
        let up = spawn_tls(Reply::Ok, &pki).await;
        let mut fx = Fixtures::new();
        fx.ca_pem = Some(pki.ca_pem.clone());
        let local = std::net::IpAddr::V4(local_ip());
        for h in ["api.pub.test", "api.acme.test"] {
            fx.resolver.set(h, &[local]);
        }
        let id = format!("pub-{}", slug("headers_public_and_dynamic_strip_set"));
        fx.entries
            .push(public_entry(&id, &["api.pub.test"], &[up.port()], true));
        fx.service_policy = Some(dynamic_policy(up.port()));
        let (owner, svc) = (Uuid::new_v4(), Uuid::new_v4());
        let desc = descriptor(
            owner,
            svc,
            "api.acme.test",
            up.port(),
            ServicePosition::Bearer,
        );
        let binding = Some(kubeclaw_broker::HostBinding {
            host: "api.acme.test".to_string(),
            port: up.port(),
        });
        fx.secrets
            .put_managed(managed_locator(owner, svc), SECRET, binding);
        let pub_token = fx.token("job-1", "user:alice", &[&id]);
        let svc_token = fx.user_token(owner, std::slice::from_ref(&desc), "turn-1");
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let public = RawReq::get(&format!("/{id}/api.pub.test:{}/p", up.port()));
        let r = send(w, with_caller_headers(public, &pub_token))
            .await
            .expect("response");
        assert_eq!(r.status, 200, "public: {}", r.text());
        assert_only_keep(&up.seen()[0], "public", &[], &[]);
        let dynamic = RawReq::get(&format!("/s/{svc}/d"));
        let r = send(w, with_caller_headers(dynamic, &svc_token))
            .await
            .expect("response");
        assert_eq!(r.status, 200, "dynamic: {}", r.text());
        let seen = &up.seen()[1];
        // `proxy-authorization` on `/s/` is `headers_today_dynamic_proxy_authorization_forwarded`.
        assert_only_keep(
            seen,
            "dynamic",
            &["authorization"],
            &["proxy-authorization"],
        );
        assert_eq!(
            values(seen, "authorization"),
            vec![format!("Bearer {SECRET}")]
        );
    }
    .boxed()
}

/// R10 on the public path form and `/s/<uuid>`: the same client headers never reach the upstream, a control header does.
fn headers_routing_headers_stripped_on_public_and_dynamic(
    plane: &dyn DataPlane,
) -> BoxFuture<'_, ()> {
    async move {
        let pki = Pki::new(&["api.pub.test", "api.acme.test"], &[]);
        let up = spawn_tls(Reply::Ok, &pki).await;
        let mut fx = Fixtures::new();
        fx.ca_pem = Some(pki.ca_pem.clone());
        let local = std::net::IpAddr::V4(local_ip());
        for h in ["api.pub.test", "api.acme.test"] {
            fx.resolver.set(h, &[local]);
        }
        let id = format!(
            "pub-{}",
            slug("headers_routing_headers_stripped_on_public_and_dynamic")
        );
        fx.entries
            .push(public_entry(&id, &["api.pub.test"], &[up.port()], true));
        fx.service_policy = Some(dynamic_policy(up.port()));
        let (owner, svc) = (Uuid::new_v4(), Uuid::new_v4());
        let desc = descriptor(
            owner,
            svc,
            "api.acme.test",
            up.port(),
            ServicePosition::Bearer,
        );
        let binding = Some(kubeclaw_broker::HostBinding {
            host: "api.acme.test".to_string(),
            port: up.port(),
        });
        fx.secrets
            .put_managed(managed_locator(owner, svc), SECRET, binding);
        let pub_token = fx.token("job-1", "user:alice", &[&id]);
        let svc_token = fx.user_token(owner, std::slice::from_ref(&desc), "turn-1");
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let public = RawReq::get(&format!("/{id}/api.pub.test:{}/p", up.port())).token(&pub_token);
        let dynamic = RawReq::get(&format!("/s/{svc}/d")).token(&svc_token);
        for (i, (route, req)) in [("public", public), ("dynamic", dynamic)]
            .into_iter()
            .enumerate()
        {
            let req = req
                .header("x-kubeclaw-cluster", "other")
                .header("x-envoy-original-dst-host", "127.0.0.1:1")
                .header("x-kubeclaw-anything", "1")
                .header("x-envoy-foo", "1")
                .header("x-keep", "1");
            let r = send(w, req).await.expect("response");
            assert_eq!(r.status, 200, "{route}: {}", r.text());
            let seen = &up.seen()[i];
            for name in [
                "x-kubeclaw-cluster",
                "x-envoy-original-dst-host",
                "x-envoy-foo",
            ] {
                assert_eq!(
                    values(seen, name),
                    Vec::<&str>::new(),
                    "{route} {name}: {:?}",
                    seen.headers
                );
            }
            assert_eq!(
                values(seen, "x-kubeclaw-anything"),
                vec!["1"],
                "{route}: {:?}",
                seen.headers
            );
            assert_eq!(
                values(seen, "x-keep"),
                vec!["1"],
                "{route}: {:?}",
                seen.headers
            );
        }
    }
    .boxed()
}

fn assert_body_has_no_seed(r: &RawResp, route: &str) {
    assert!(
        !r.text().contains("signing_key_seed"),
        "{route} leaks the seed"
    );
}

/// `/healthz`, `/keys`, `/keys.jwks` and `/verify` answer on their own, whatever routing headers the client sets.
fn headers_non_authz_routes_not_steerable(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let (_up, fx, _token) = one(&entry_id("headers_non_authz_routes_not_steerable")).await;
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let steer = |req: RawReq| {
            req.header("x-kubeclaw-cluster", "other")
                .header("x-envoy-original-dst-host", "127.0.0.1:1")
        };
        let plain = send(w, RawReq::get("/healthz")).await.expect("response");
        assert_eq!((plain.status, plain.text().as_str()), (200, "ok"));
        let r = send(w, steer(RawReq::get("/healthz")))
            .await
            .expect("response");
        assert_eq!(
            (r.status, r.text().as_str()),
            (200, "ok"),
            "healthz steered"
        );
        for route in ["/keys", "/keys.jwks"] {
            let plain = send(w, RawReq::get(route)).await.expect("response");
            assert_eq!(plain.status, 200, "{route}: {}", plain.text());
            let r = send(w, steer(RawReq::get(route))).await.expect("response");
            assert_eq!(r.status, 200, "{route} steered: {}", r.text());
            let json: serde_json::Value = serde_json::from_slice(&r.body).expect("JSON body");
            assert!(json.is_object(), "{route}: {json}");
            assert_body_has_no_seed(&r, route);
            assert_eq!(r.body, plain.body, "{route} differs when steered");
        }
        let r = send(w, steer(verify_unknown())).await.expect("response");
        let plain = send(w, verify_unknown()).await.expect("response");
        assert_eq!(
            (r.status, r.body.clone()),
            (plain.status, plain.body.clone()),
            "verify steered"
        );
        // The refusal itself is `headers_today_verify_unknown_entry_401`.
        assert!(r.status >= 400, "{}", r.text());
    }
    .boxed()
}

/// Only `/verify/<one segment>` is the verify route. `/verify/`, `/verify/a/` and `/verify/a/b` are ordinary requests
/// (the proxy handler: an entry named `verify`), so each is answered exactly as the same shape under another name is.
fn headers_verify_lookalike_paths_are_ordinary_requests(
    plane: &dyn DataPlane,
) -> BoxFuture<'_, ()> {
    async move {
        let (_up, fx, _token) = one(&entry_id(
            "headers_verify_lookalike_paths_are_ordinary_requests",
        ))
        .await;
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let control = send(w, verify_unknown()).await.expect("response");
        assert_eq!(
            control.status, 401,
            "positive control: the verify route itself"
        );
        for tail in ["/", "/a/", "/a/b"] {
            for method in ["GET", "POST"] {
                let ask = |head: &str| {
                    RawReq::get(&format!("{head}{tail}"))
                        .method(method)
                        .header("content-type", "application/json")
                        .body("{}")
                };
                let lookalike = send(w, ask("/verify")).await.expect("response");
                let ordinary = send(w, ask("/vrfy")).await.expect("response");
                assert_eq!(
                    (lookalike.status, lookalike.body.clone()),
                    (ordinary.status, ordinary.body.clone()),
                    "{method} /verify{tail} is answered unlike /vrfy{tail}: {} / {}",
                    lookalike.text(),
                    ordinary.text()
                );
            }
        }
    }
    .boxed()
}

fn verify_unknown() -> RawReq {
    RawReq::get("/verify/no-such-entry")
        .method("POST")
        .header("content-type", "application/json")
        .body(r#"{"message":"x","signature":"y"}"#)
}

/// SPEC-DELTA pin: `/verify` of an unknown entry without a token is 401, not 404.
fn headers_today_verify_unknown_entry_401(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let (_up, fx, _token) = one(&entry_id("headers_today_verify_unknown_entry_401")).await;
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let control = send(w, RawReq::get("/healthz")).await.expect("response");
        assert_eq!(control.status, 200, "control: {}", control.text());
        let r = send(w, verify_unknown()).await.expect("response");
        // SPEC-DELTA: spec assumed 404 for an unknown entry; today 401 `missing capability token` (the token check
        // precedes the entry lookup on `/verify`); pinned as observed.
        assert_eq!(
            (r.status, r.text().as_str()),
            (401, "missing capability token"),
            "verify of an unknown entry"
        );
    }
    .boxed()
}

/// SPEC-DELTA pin: the broker's URL join removes a dot segment from the tail.
fn headers_today_dot_segment_removed(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("headers_today_dot_segment_removed");
        let (up, fx, token) = one(&id).await;
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let control = send(w, RawReq::get(&format!("/{id}/a//b")).token(&token))
            .await
            .expect("response");
        assert_eq!(control.status, 200, "control: {}", control.text());
        assert_eq!(up.seen()[0].target, "/a//b");
        let r = send(w, RawReq::get(&format!("/{id}/a/./b")).token(&token))
            .await
            .expect("response");
        assert_eq!(r.status, 200, "{}", r.text());
        // SPEC-DELTA: spec assumed `/a/./b` reaches the upstream byte-identical; today the broker's URL join removes
        // the dot segment (`/a/b`).
        assert_eq!(up.seen()[1].target, "/a/b");
    }
    .boxed()
}

/// SPEC-DELTA pin: a client `proxy-authorization` reaches the upstream on a static `Host` entry.
fn headers_today_static_proxy_authorization_forwarded(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("headers_today_static_proxy_authorization_forwarded");
        let (up, fx, token) = one(&id).await;
        let handle = plane.start(fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{id}/x"))
            .header("proxy-authorization", "Basic Zm9vOmJhcg==")
            .token(&token);
        let r = send(handle.workload, req).await.expect("response");
        assert_eq!(r.status, 200, "{}", r.text());
        let seen = &up.seen()[0];
        // Control: the stamp is applied, so this is the real upstream request.
        assert_eq!(
            values(seen, "authorization"),
            vec![format!("Bearer {SECRET}")]
        );
        // SPEC-DELTA: spec assumed `Proxy-Authorization` is stripped on every route; today it passes through on the static
        // path (and on the dynamic one) and is stripped only on the public route; N3 must match.
        assert_eq!(
            values(seen, "proxy-authorization"),
            vec!["Basic Zm9vOmJhcg=="]
        );
    }
    .boxed()
}

/// SPEC-DELTA pin: a client `proxy-authorization` reaches the upstream on `/s/<uuid>`.
fn headers_today_dynamic_proxy_authorization_forwarded(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let pki = Pki::new(&["api.acme.test"], &[]);
        let up = spawn_tls(Reply::Ok, &pki).await;
        let mut fx = Fixtures::new();
        fx.ca_pem = Some(pki.ca_pem.clone());
        fx.resolver
            .set("api.acme.test", &[std::net::IpAddr::V4(local_ip())]);
        fx.service_policy = Some(dynamic_policy(up.port()));
        let (owner, svc) = (Uuid::new_v4(), Uuid::new_v4());
        let desc = descriptor(
            owner,
            svc,
            "api.acme.test",
            up.port(),
            ServicePosition::Bearer,
        );
        let binding = Some(kubeclaw_broker::HostBinding {
            host: "api.acme.test".to_string(),
            port: up.port(),
        });
        fx.secrets
            .put_managed(managed_locator(owner, svc), SECRET, binding);
        let svc_token = fx.user_token(owner, std::slice::from_ref(&desc), "turn-1");
        let handle = plane.start(fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/s/{svc}/d"))
            .header("proxy-authorization", "Basic Y2FsbGVy")
            .token(&svc_token);
        let r = send(handle.workload, req).await.expect("response");
        assert_eq!(r.status, 200, "dynamic: {}", r.text());
        let seen = &up.seen()[0];
        // Control: the stamp is applied, so this is the real upstream request.
        assert_eq!(
            values(seen, "authorization"),
            vec![format!("Bearer {SECRET}")]
        );
        // SPEC-DELTA: spec assumed `proxy-authorization` is stripped on `/s/` as on public; today it passes through on
        // static and dynamic routes and is stripped only on the public route (N3 must match).
        assert_eq!(values(seen, "proxy-authorization"), vec!["Basic Y2FsbGVy"]);
    }
    .boxed()
}
