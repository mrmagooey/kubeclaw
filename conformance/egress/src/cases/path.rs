//! Catalog `Host` path proxy: `/<id>/<path>`.

use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use kubeclaw_broker::{CatalogEntry, CredentialPosition, Destination, UpstreamScheme};

use crate::client::{send, RawReq, RawResp};
use crate::fixtures::{host_entry, local_ip, range_entry, slug, Fixtures, Pki};
use crate::plane::DataPlane;
use crate::runner::{Area, Case, Scope};
use crate::upstream::{closed_port, spawn_http, spawn_tls, Reply, Seen, Upstream};

macro_rules! case {
    ($name:ident) => {
        Case {
            name: stringify!($name),
            area: Area::Path,
            scope: Scope::All,
            run: |p| $name(p).boxed(),
        }
    };
}

pub fn cases() -> Vec<Case> {
    vec![
        case!(path_bearer_header_stamped),
        case!(path_named_header_stamped),
        case!(path_query_stamped_caller_pair_removed),
        case!(path_body_form_stamped),
        case!(path_basic_stamped),
        case!(path_json_body_stamped),
        case!(path_client_authorization_never_reaches_upstream),
        case!(path_passthrough_entry_needs_no_token),
        case!(path_range_entry_dials_path_destination),
        case!(path_static_denied_destination_403),
        case!(path_static_https_reaches_tls_upstream),
        case!(path_status_and_redirect_relayed_verbatim),
        case!(path_response_headers_stripped),
        case!(path_204_reply_carries_no_content_length),
        case!(path_upstream_101_becomes_502),
        case!(path_upstream_closing_before_headers_becomes_502),
        case!(path_upstream_101_with_upgrade_headers_becomes_502),
        case!(path_upstream_101_with_bare_websocket_upgrade_becomes_502),
        case!(path_upstream_unreachable_502),
    ]
}

const FORM: (&str, &str) = ("content-type", "application/x-www-form-urlencoded");
const JSON: (&str, &str) = ("content-type", "application/json");

/// One plain-http `Host` entry with a file secret, its upstream, a token naming it, and the fixtures to start.
struct Setup {
    id: String,
    up: Upstream,
    fx: Fixtures,
    token: String,
}

async fn setup(name: &str, reply: Reply, position: CredentialPosition, secret: &str) -> Setup {
    let id = format!("up-{}", slug(name));
    let up = spawn_http(reply).await;
    let mut fx = Fixtures::new();
    fx.secrets.put_file("up-secret", "token", secret);
    fx.entries
        .push(host_entry(&id, &up, Some("up-secret"), position));
    let token = fx.token("job-1", "user:alice", &[&id]);
    Setup { id, up, fx, token }
}

fn header_values<'a>(seen: &'a Seen, name: &str) -> Vec<&'a str> {
    seen.headers
        .iter()
        .filter(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
        .collect()
}

fn pairs(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (p.to_string(), String::new()),
        })
        .collect()
}

fn values_of(pairs: &[(String, String)], key: &str) -> Vec<String> {
    pairs
        .iter()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .collect()
}

fn set_port(e: &mut CatalogEntry, new_port: u16) {
    match &mut e.destination {
        Destination::Host { port, .. } => *port = new_port,
        other => panic!("not a Host entry: {other:?}"),
    }
}

fn no_leak(seen: &Seen) {
    assert!(
        !seen.headers.iter().any(|(k, _)| k == "x-kubeclaw-token"),
        "token header leaked upstream: {:?}",
        seen.headers
    );
}

/// The broker stamps `Authorization: Bearer <secret>` on a header-position entry, strips the caller's token header and
/// forwards the path and query untouched.
fn path_bearer_header_stamped(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = format!("up-{}", slug("path_bearer_header_stamped"));
        let up = spawn_http(Reply::Ok).await;
        let mut fx = Fixtures::new();
        fx.secrets.put_file("up-secret", "token", "s3cret-bearer");
        fx.entries.push(host_entry(
            &id,
            &up,
            Some("up-secret"),
            CredentialPosition::Header,
        ));
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");

        let resp = send(
            handle.workload,
            RawReq::get(&format!("/{id}/v1/x?q=1")).token(&token),
        )
        .await
        .expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        assert_eq!(resp.text(), "up-ok");
        assert_eq!(up.hits(), 1);
        let seen = up.seen();
        assert_eq!(seen[0].target, "/v1/x?q=1");
        let auth: Vec<_> = seen[0]
            .headers
            .iter()
            .filter(|(k, _)| k == "authorization")
            .collect();
        assert_eq!(auth.len(), 1, "{:?}", seen[0].headers);
        assert_eq!(auth[0].1, "Bearer s3cret-bearer");
        assert!(
            !seen[0].headers.iter().any(|(k, _)| k == "x-kubeclaw-token"),
            "token header leaked upstream: {:?}",
            seen[0].headers
        );
    }
    .boxed()
}

/// `NamedHeader` stamps the raw secret (no `Bearer `) into the named header and sets no `Authorization`.
fn path_named_header_stamped(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let pos = CredentialPosition::NamedHeader {
            name: "X-Api-Key".to_string(),
        };
        let s = setup("path_named_header_stamped", Reply::Ok, pos, "s3cret-named").await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{}/v1/x", s.id)).token(&s.token);
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        let seen = &s.up.seen()[0];
        assert_eq!(header_values(seen, "x-api-key"), vec!["s3cret-named"]);
        assert!(
            header_values(seen, "authorization").is_empty(),
            "{:?}",
            seen.headers
        );
        no_leak(seen);
    }
    .boxed()
}

/// `Query` replaces every caller pair naming the parameter and keeps the others.
fn path_query_stamped_caller_pair_removed(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let pos = CredentialPosition::Query {
            param: "api_key".to_string(),
        };
        let s = setup(
            "path_query_stamped_caller_pair_removed",
            Reply::Ok,
            pos,
            "s3cret-query",
        )
        .await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{}/v1/x?api_key=evil&keep=1", s.id)).token(&s.token);
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        let target = s.up.seen()[0].target.clone();
        let (path, query) = target.split_once('?').expect("query kept");
        assert_eq!(path, "/v1/x");
        let q = pairs(query);
        assert_eq!(values_of(&q, "api_key"), vec!["s3cret-query"], "{target}");
        assert_eq!(values_of(&q, "keep"), vec!["1"], "{target}");
        assert!(!target.contains("evil"), "{target}");
    }
    .boxed()
}

/// `Body` replaces the form field and re-frames the body: the upstream's content-length matches what it received.
fn path_body_form_stamped(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let pos = CredentialPosition::Body {
            field: "token".to_string(),
        };
        let s = setup("path_body_form_stamped", Reply::Ok, pos, "s3cret-form").await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{}/submit", s.id))
            .method("POST")
            .token(&s.token)
            .header(FORM.0, FORM.1)
            .body("token=evil&a=1");
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        let seen = &s.up.seen()[0];
        let body = String::from_utf8(seen.body.clone()).unwrap();
        let q = pairs(&body);
        assert_eq!(values_of(&q, "token"), vec!["s3cret-form"], "{body}");
        assert_eq!(values_of(&q, "a"), vec!["1"], "{body}");
        assert!(!body.contains("evil"), "{body}");
        assert_eq!(
            header_values(seen, "content-length"),
            vec![seen.body.len().to_string()]
        );
    }
    .boxed()
}

/// `Basic` builds `Authorization: Basic base64(<form username>:<secret>)`.
fn path_basic_stamped(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        use base64::Engine;
        let pos = CredentialPosition::Basic {
            username_field: "user".to_string(),
        };
        let s = setup("path_basic_stamped", Reply::Ok, pos, "s3cret-basic").await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{}/login", s.id))
            .method("POST")
            .token(&s.token)
            .header(FORM.0, FORM.1)
            .body("user=alice");
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        let seen = &s.up.seen()[0];
        let want = base64::engine::general_purpose::STANDARD.encode("alice:s3cret-basic");
        assert_eq!(
            header_values(seen, "authorization"),
            vec![format!("Basic {want}")]
        );
        no_leak(seen);
    }
    .boxed()
}

/// `JsonBody` sets the top-level member and leaves the others.
fn path_json_body_stamped(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let pos = CredentialPosition::JsonBody {
            field: "api_key".to_string(),
        };
        let s = setup("path_json_body_stamped", Reply::Ok, pos, "s3cret-json").await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{}/rpc", s.id))
            .method("POST")
            .token(&s.token)
            .header(JSON.0, JSON.1)
            .body(r#"{"a":1,"api_key":"evil"}"#);
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        let seen = &s.up.seen()[0];
        let v: serde_json::Value = serde_json::from_slice(&seen.body).expect("json body");
        assert_eq!(v["api_key"], "s3cret-json", "{v}");
        assert_eq!(v["a"], 1, "{v}");
        assert!(!String::from_utf8_lossy(&seen.body).contains("evil"));
    }
    .boxed()
}

/// A caller's own `Authorization` never reaches the upstream: replaced on a credentialed entry, dropped on an open one.
fn path_client_authorization_never_reaches_upstream(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "path_client_authorization_never_reaches_upstream";
        let mut s = setup(name, Reply::Ok, CredentialPosition::Header, "s3cret-auth").await;
        let open_id = format!("open-{}", slug(name));
        s.fx.entries.push(host_entry(
            &open_id,
            &s.up,
            None,
            CredentialPosition::Header,
        ));
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{}/x", s.id))
            .token(&s.token)
            .header("Authorization", "Bearer client-own");
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        assert_eq!(
            header_values(&s.up.seen()[0], "authorization"),
            vec!["Bearer s3cret-auth"]
        );
        let req =
            RawReq::get(&format!("/{open_id}/x")).header("Authorization", "Bearer client-own");
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        let seen = s.up.seen();
        assert_eq!(seen.len(), 2);
        assert!(
            header_values(&seen[1], "authorization").is_empty(),
            "{:?}",
            seen[1].headers
        );
    }
    .boxed()
}

/// An entry without `credential_ref` needs no token and relays the caller's other headers untouched.
fn path_passthrough_entry_needs_no_token(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = format!("up-{}", slug("path_passthrough_entry_needs_no_token"));
        let up = spawn_http(Reply::Ok).await;
        let mut fx = Fixtures::new();
        fx.entries
            .push(host_entry(&id, &up, None, CredentialPosition::Header));
        let handle = plane.start(fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{id}/v1/x"))
            .header("x-api-key", "k")
            .header("x-kubeclaw-delegation", "d");
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        let seen = &up.seen()[0];
        assert_eq!(header_values(seen, "x-api-key"), vec!["k"]);
        assert_eq!(header_values(seen, "x-kubeclaw-delegation"), vec!["d"]);
    }
    .boxed()
}

fn denied(resp: &RawResp) {
    assert_eq!(resp.status, 403, "{}", resp.text());
    assert_eq!(resp.text(), "destination not allowed");
}

/// A `Range` entry dials the `<ip>:<port>` in the request path, inside its CIDR and ports only.
fn path_range_entry_dials_path_destination(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = format!("rng-{}", slug("path_range_entry_dials_path_destination"));
        let up = spawn_http(Reply::Ok).await;
        let mut fx = Fixtures::new();
        fx.secrets.put_file("up-secret", "token", "s3cret-range");
        fx.entries
            .push(range_entry(&id, &up, CredentialPosition::Header));
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let ip = local_ip();
        let ok = RawReq::get(&format!("/{id}/{ip}:{}/rest", up.port())).token(&token);
        let resp = send(handle.workload, ok).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        assert_eq!(up.seen()[0].target, "/rest");
        assert_eq!(up.hits(), 1);
        let other_port = RawReq::get(&format!("/{id}/{ip}:{}/rest", closed_port())).token(&token);
        denied(&send(handle.workload, other_port).await.expect("response"));
        let other_ip = RawReq::get(&format!("/{id}/198.51.100.7:{}/rest", up.port())).token(&token);
        denied(&send(handle.workload, other_ip).await.expect("response"));
        assert_eq!(up.hits(), 1, "a denied destination was dialled");
    }
    .boxed()
}

/// A host the system resolver answers with loopback is denied before any dial; the `local_ip` entry is the control.
fn path_static_denied_destination_403(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "path_static_denied_destination_403";
        let mut s = setup(name, Reply::Ok, CredentialPosition::Header, "s3cret-deny").await;
        let bad_id = format!("lo-{}", slug(name));
        let mut bad = host_entry(
            &bad_id,
            &s.up,
            Some("up-secret"),
            CredentialPosition::Header,
        );
        bad.destination = Destination::Host {
            host: "localhost".to_string(),
            port: s.up.port(),
        };
        s.fx.entries.push(bad);
        s.fx.resolver.set(
            "localhost",
            &[std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)],
        );
        let bad_token = s.fx.token("job-1", "user:alice", &[&bad_id]);
        let handle = plane.start(s.fx).await.expect("plane starts");
        let ok = RawReq::get(&format!("/{}/x", s.id)).token(&s.token);
        let resp = send(handle.workload, ok).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        assert_eq!(s.up.hits(), 1);
        let bad = RawReq::get(&format!("/{bad_id}/x")).token(&bad_token);
        denied(&send(handle.workload, bad).await.expect("response"));
        assert_eq!(s.up.hits(), 1, "the denied destination was dialled");
    }
    .boxed()
}

/// An `Https` entry reaches a TLS upstream whose certificate has an IP SAN, trusting the plane's CA bundle.
fn path_static_https_reaches_tls_upstream(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "path_static_https_reaches_tls_upstream";
        let id = format!("up-{}", slug(name));
        let pki = Pki::new(&[], &[local_ip()]);
        let up = spawn_tls(Reply::Ok, &pki).await;
        let mut fx = Fixtures::new();
        fx.ca_pem = Some(pki.ca_pem.clone());
        fx.secrets.put_file("up-secret", "token", "s3cret-tls");
        let mut e = host_entry(&id, &up, Some("up-secret"), CredentialPosition::Header);
        e.scheme = UpstreamScheme::Https;
        fx.entries.push(e);
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{id}/secure")).token(&token);
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        assert_eq!(resp.text(), "up-ok");
        let seen = &up.seen()[0];
        assert_eq!(
            header_values(seen, "authorization"),
            vec!["Bearer s3cret-tls"]
        );
    }
    .boxed()
}

/// A redirect is relayed, not followed; a non-200 status and its body are relayed verbatim.
fn path_status_and_redirect_relayed_verbatim(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "path_status_and_redirect_relayed_verbatim";
        let target = "http://elsewhere.invalid/x";
        let mut r = setup(
            name,
            Reply::Redirect(target),
            CredentialPosition::Header,
            "s3cret-r",
        )
        .await;
        let teapot = spawn_http(Reply::Status(418, "teapot")).await;
        let tea_id = format!("tea-{}", slug(name));
        r.fx.entries.push(host_entry(
            &tea_id,
            &teapot,
            Some("up-secret"),
            CredentialPosition::Header,
        ));
        let tea_token = r.fx.token("job-1", "user:alice", &[&tea_id]);
        let handle = plane.start(r.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{}/x", r.id)).token(&r.token);
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 302, "{}", resp.text());
        assert_eq!(resp.header("location"), Some(target));
        assert_eq!(r.up.hits(), 1, "the redirect was followed");
        let req = RawReq::get(&format!("/{tea_id}/x")).token(&tea_token);
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 418);
        assert_eq!(resp.text(), "teapot");
    }
    .boxed()
}

/// Hop-by-hop response headers are stripped, the others relayed, and the upstream's `Content-Length` frames the relayed body (a
/// streamed download keeps its size, and an upstream that ends early is a short body, not a clean chunked end).
fn path_response_headers_stripped(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let reply = Reply::Custom {
            status: 200,
            headers: vec![
                ("Keep-Alive".to_string(), "timeout=5".to_string()),
                ("Proxy-Connection".to_string(), "x".to_string()),
                ("X-Custom".to_string(), "y".to_string()),
            ],
            body: b"abcd".to_vec(),
        };
        let s = setup(
            "path_response_headers_stripped",
            reply,
            CredentialPosition::Header,
            "s3cret-h",
        )
        .await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{}/x", s.id)).token(&s.token);
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        assert_eq!(resp.header("x-custom"), Some("y"), "{:?}", resp.headers);
        assert!(resp.header("keep-alive").is_none(), "{:?}", resp.headers);
        assert!(
            resp.header("proxy-connection").is_none(),
            "{:?}",
            resp.headers
        );
        assert_eq!(
            resp.header("content-length"),
            Some("4"),
            "{:?}",
            resp.headers
        );
        assert!(
            resp.header("transfer-encoding").is_none(),
            "{:?}",
            resp.headers
        );
        assert_eq!(resp.text(), "abcd");
    }
    .boxed()
}

/// RFC 9110 section 8.6: a 204 carries no `Content-Length`. The stub upstream frames every reply with one, so a plane that
/// relayed it would send it.
fn path_204_reply_carries_no_content_length(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let reply = Reply::Custom {
            status: 204,
            headers: vec![],
            body: vec![],
        };
        let s = setup(
            "path_204_reply_carries_no_content_length",
            reply,
            CredentialPosition::Header,
            "s3cret-204",
        )
        .await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{}/x", s.id)).token(&s.token);
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 204, "{}", resp.text());
        assert!(
            resp.header("content-length").is_none(),
            "{:?}",
            resp.headers
        );
    }
    .boxed()
}

/// An upstream that reads the request and closes without answering is a 502 `upstream request failed` (never the
/// overload answer).
fn path_upstream_closing_before_headers_becomes_502(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = setup(
            "path_upstream_closing_before_headers_becomes_502",
            Reply::Close,
            CredentialPosition::Header,
            "s3cret-close",
        )
        .await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{}/x", s.id)).token(&s.token);
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 502, "{}", resp.text());
        assert_eq!(resp.text(), "upstream request failed");
        assert_eq!(s.up.hits(), 1, "the request reached the upstream");
    }
    .boxed()
}

/// An upstream 101 on a plain request is not relayed: 502.
fn path_upstream_101_becomes_502(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let reply = Reply::Custom {
            status: 101,
            headers: vec![],
            body: vec![],
        };
        let s = setup(
            "path_upstream_101_becomes_502",
            reply,
            CredentialPosition::Header,
            "s3cret-101",
        )
        .await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{}/x", s.id)).token(&s.token);
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 502, "{}", resp.text());
        assert_eq!(resp.text(), "upstream request failed");
    }
    .boxed()
}

/// An upstream 101 is not relayed on a path request even when the client sent upgrade headers: only the WebSocket route
/// relays one. `foo` and `h2c` are no handshake.
fn path_upstream_101_with_upgrade_headers_becomes_502(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let reply = Reply::Custom {
            status: 101,
            headers: vec![],
            body: vec![],
        };
        let s = setup(
            "path_upstream_101_with_upgrade_headers_becomes_502",
            reply,
            CredentialPosition::Header,
            "s3cret-101u",
        )
        .await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        for upgrade in ["foo", "h2c"] {
            let req = RawReq::get(&format!("/{}/x", s.id))
                .token(&s.token)
                .header("upgrade", upgrade)
                .header("connection", "upgrade");
            let resp = send(handle.workload, req).await.expect(upgrade);
            assert_eq!(resp.status, 502, "upgrade: {upgrade}: {}", resp.text());
            assert_eq!(resp.text(), "upstream request failed", "upgrade: {upgrade}");
        }
    }
    .boxed()
}

/// A bare `Upgrade: websocket` (no version or key: not a handshake, so a path request) is not relayed either.
fn path_upstream_101_with_bare_websocket_upgrade_becomes_502(
    plane: &dyn DataPlane,
) -> BoxFuture<'_, ()> {
    async move {
        let reply = Reply::Custom {
            status: 101,
            headers: vec![],
            body: vec![],
        };
        let s = setup(
            "path_upstream_101_with_bare_websocket_upgrade_becomes_502",
            reply,
            CredentialPosition::Header,
            "s3cret-101w",
        )
        .await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{}/x", s.id))
            .token(&s.token)
            .header("upgrade", "websocket")
            .header("connection", "upgrade");
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 502, "{}", resp.text());
        assert_eq!(resp.text(), "upstream request failed");
    }
    .boxed()
}

/// A refused upstream connection is a 502 with the generic body.
fn path_upstream_unreachable_502(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "path_upstream_unreachable_502";
        let mut s = setup(name, Reply::Ok, CredentialPosition::Header, "s3cret-down").await;
        set_port(&mut s.fx.entries[0], closed_port());
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{}/x", s.id)).token(&s.token);
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 502, "{}", resp.text());
        assert_eq!(resp.text(), "upstream request failed");
        assert_eq!(s.up.hits(), 0);
    }
    .boxed()
}
