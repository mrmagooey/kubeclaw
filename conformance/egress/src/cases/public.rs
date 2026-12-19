//! `Public` entries on the path form: `/<id>/<host>:<port>/<path>`, and the destination policy behind it.

use std::net::{IpAddr, Ipv4Addr};

use futures_util::future::BoxFuture;
use futures_util::FutureExt;

use crate::client::{send, RawReq};
use crate::fixtures::{local_ip, public_entry, slug, Fixtures, Pki};
use crate::plane::{wait_event_matching, wait_events, DataPlane};
use crate::runner::{Area, Case, Scope};
use crate::upstream::{spawn_http, spawn_tls, Reply, Upstream};

macro_rules! case {
    ($name:ident) => {
        Case {
            name: stringify!($name),
            area: Area::Public,
            scope: Scope::All,
            run: |p| $name(p).boxed(),
        }
    };
}

pub fn cases() -> Vec<Case> {
    vec![
        case!(public_allowed_host_reaches_tls_upstream),
        case!(public_host_port_malformed_not_admitted_403),
        case!(public_denied_address_403_without_dial),
        case!(public_private_space_needs_opening),
        case!(public_tls_san_mismatch_per_name),
        case!(public_https_only_no_plaintext_fallback),
        case!(public_redirect_not_followed),
        case!(public_no_token_and_wrong_entry_denied),
    ]
}

const DENIED: &str = "destination not allowed";
const FAILED: &str = "upstream request failed";
const HOSTS: [&str; 3] = ["api.pub.test", "x.pub.test", "wrong.pub.test"];

fn local() -> IpAddr {
    IpAddr::V4(local_ip())
}

/// A TLS upstream whose certificate names `api.pub.test` and `x.pub.test` (not `wrong.pub.test`), fixtures trusting its
/// CA and mapping all three names to this host, and one open public entry named after the case.
struct Setup {
    id: String,
    up: Upstream,
    fx: Fixtures,
}

async fn setup(case: &str, reply: Reply) -> Setup {
    let pki = Pki::new(&["api.pub.test", "x.pub.test"], &[]);
    let up = spawn_tls(reply, &pki).await;
    let mut fx = Fixtures::new();
    fx.ca_pem = Some(pki.ca_pem.clone());
    for h in HOSTS {
        fx.resolver.set(h, &[local()]);
    }
    let id = format!("pub-{}", slug(case));
    fx.entries
        .push(public_entry(&id, &HOSTS, &[up.port()], true));
    Setup { id, up, fx }
}

fn path(id: &str, host: &str, port: u16) -> String {
    format!("/{id}/{host}:{port}/v1/ping?z=1")
}

fn ping(id: &str, host: &str, port: u16, token: &str) -> RawReq {
    RawReq::get(&path(id, host, port)).token(token)
}

/// An admitted host reaches a TLS upstream, with the caller's `Host` replaced by the path's and every caller credential
/// header dropped.
fn public_allowed_host_reaches_tls_upstream(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = setup("public_allowed_host_reaches_tls_upstream", Reply::Ok).await;
        let token = s.fx.token("job-1", "user:alice", &[&s.id]);
        let resolver = s.fx.resolver.clone();
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = ping(&s.id, "api.pub.test", s.up.port(), &token)
            .header("authorization", "Bearer caller")
            .header("proxy-authorization", "Basic Y2FsbGVy");
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        assert_eq!(resp.text(), "up-ok");
        let seen = s.up.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].target, "/v1/ping?z=1");
        let host: Vec<&str> = seen[0]
            .headers
            .iter()
            .filter(|(k, _)| k == "host")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(host, vec![format!("api.pub.test:{}", s.up.port())]);
        for name in ["authorization", "proxy-authorization", "x-kubeclaw-token"] {
            assert!(
                !seen[0].headers.iter().any(|(k, _)| k == name),
                "{name} reached the upstream: {:?}",
                seen[0].headers
            );
        }
        assert!(resolver.lookups("api.pub.test") >= 1);
    }
    .boxed()
}

/// A host or port the entry does not admit, or one that is not a plain lower-case DNS name, is refused before any dial.
fn public_host_port_malformed_not_admitted_403(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = setup("public_host_port_malformed_not_admitted_403", Reply::Ok).await;
        let token = s.fx.token("job-1", "user:alice", &[&s.id]);
        let handle = plane.start(s.fx).await.expect("plane starts");
        let port = s.up.port();
        let resp = send(handle.workload, ping(&s.id, "api.pub.test", port, &token))
            .await
            .expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        assert_eq!(s.up.hits(), 1);
        let bad = [
            format!("other.pub.test:{port}"),
            "api.pub.test:1".to_string(),
            format!("127.0.0.1:{port}"),
            format!("API.pub.test:{port}"),
            format!("api.pub.test.:{port}"),
        ];
        for target in &bad {
            let req = RawReq::get(&format!("/{}/{target}/v1/ping", s.id)).token(&token);
            let resp = send(handle.workload, req).await.expect("response");
            assert_eq!(resp.status, 403, "{target}: {}", resp.text());
            assert_eq!(resp.text(), DENIED, "{target}");
        }
        assert_eq!(s.up.hits(), 1, "a refused destination was dialled");
        for dest in ["other.pub.test", "api.pub.test:1"] {
            let hit = wait_event_matching(handle.obs.as_ref(), &s.id, |e| {
                e.dest.starts_with(dest) && e.reason == "not_admitted"
            })
            .await;
            assert!(
                hit.is_some(),
                "no not_admitted event for {dest}: {:?}",
                handle.obs.events(&s.id)
            );
        }
    }
    .boxed()
}

/// A name that resolves to a denied address (loopback) is refused without a dial; the same name on this host's address
/// is admitted.
fn public_denied_address_403_without_dial(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = setup("public_denied_address_403_without_dial", Reply::Ok).await;
        let token = s.fx.token("job-1", "user:alice", &[&s.id]);
        let resolver = s.fx.resolver.clone();
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = ping(&s.id, "api.pub.test", s.up.port(), &token);
        let resp = send(handle.workload, req.clone()).await.expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        assert_eq!(s.up.hits(), 1);
        resolver.set("api.pub.test", &[IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        let resp = send(handle.workload, req).await.expect("response");
        assert_eq!(resp.status, 403, "{}", resp.text());
        assert_eq!(resp.text(), DENIED);
        assert_eq!(s.up.hits(), 1, "the denied address was dialled");
    }
    .boxed()
}

/// Private space is closed unless the entry's own `allow_private_cidrs` opens it: a name mapped to 10.1.2.3 is refused
/// by the closed entry, while the opened entry answers.
fn public_private_space_needs_opening(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let mut s = setup("public_private_space_needs_opening", Reply::Ok).await;
        let closed = format!("closed-{}", slug("public_private_space_needs_opening"));
        s.fx.entries.push(public_entry(
            &closed,
            &["priv.pub.test"],
            &[s.up.port()],
            false,
        ));
        s.fx.resolver
            .set("priv.pub.test", &[IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3))]);
        let token = s.fx.token("job-1", "user:alice", &[&s.id, &closed]);
        let handle = plane.start(s.fx).await.expect("plane starts");
        let port = s.up.port();
        let resp = send(handle.workload, ping(&s.id, "api.pub.test", port, &token))
            .await
            .expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        let resp = send(
            handle.workload,
            ping(&closed, "priv.pub.test", port, &token),
        )
        .await
        .expect("response");
        assert_eq!(resp.status, 403, "{}", resp.text());
        assert_eq!(resp.text(), DENIED);
        assert_eq!(s.up.hits(), 1);
    }
    .boxed()
}

/// The certificate is verified against the requested name, per name: `wrong.pub.test` reaches the same upstream but is
/// absent from the SANs.
fn public_tls_san_mismatch_per_name(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = setup("public_tls_san_mismatch_per_name", Reply::Ok).await;
        let token = s.fx.token("job-1", "user:alice", &[&s.id]);
        let handle = plane.start(s.fx).await.expect("plane starts");
        let port = s.up.port();
        let resp = send(handle.workload, ping(&s.id, "api.pub.test", port, &token))
            .await
            .expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        let resp = send(handle.workload, ping(&s.id, "wrong.pub.test", port, &token))
            .await
            .expect("response");
        assert_eq!(resp.status, 502, "{}", resp.text());
        assert_eq!(resp.text(), FAILED);
        assert_eq!(s.up.hits(), 1, "a request crossed a failed handshake");
        let events = wait_events(handle.obs.as_ref(), &s.id, 1).await;
        assert!(
            events
                .iter()
                .any(|e| e.dest.starts_with("wrong.pub.test") && e.reason == "tls_failed"),
            "{events:?}"
        );
    }
    .boxed()
}

/// Public entries speak TLS only: a plain-http upstream gets no request, and the caller sees a 502.
fn public_https_only_no_plaintext_fallback(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let mut s = setup("public_https_only_no_plaintext_fallback", Reply::Ok).await;
        let plain = spawn_http(Reply::Ok).await;
        let plain_id = format!("plain-{}", slug("public_https_only_no_plaintext_fallback"));
        s.fx.entries
            .push(public_entry(&plain_id, &HOSTS, &[plain.port()], true));
        let token = s.fx.token("job-1", "user:alice", &[&s.id, &plain_id]);
        let handle = plane.start(s.fx).await.expect("plane starts");
        let resp = send(
            handle.workload,
            ping(&s.id, "api.pub.test", s.up.port(), &token),
        )
        .await
        .expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        let resp = send(
            handle.workload,
            ping(&plain_id, "api.pub.test", plain.port(), &token),
        )
        .await
        .expect("response");
        assert_eq!(resp.status, 502, "{}", resp.text());
        assert_eq!(resp.text(), FAILED);
        assert_eq!(plain.hits(), 0, "a plaintext request reached the upstream");
    }
    .boxed()
}

/// A redirect is relayed with its `location`, not followed.
fn public_redirect_not_followed(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let target = "https://elsewhere.pub.test/x";
        let s = setup("public_redirect_not_followed", Reply::Redirect(target)).await;
        let token = s.fx.token("job-1", "user:alice", &[&s.id]);
        let handle = plane.start(s.fx).await.expect("plane starts");
        let resp = send(
            handle.workload,
            ping(&s.id, "api.pub.test", s.up.port(), &token),
        )
        .await
        .expect("response");
        assert_eq!(resp.status, 302, "{}", resp.text());
        assert_eq!(resp.header("location"), Some(target));
        assert_eq!(s.up.hits(), 1, "the redirect was followed");
    }
    .boxed()
}

/// No token is a 401; a token that does not name the entry is a 403; a valid token is a 200.
fn public_no_token_and_wrong_entry_denied(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = setup("public_no_token_and_wrong_entry_denied", Reply::Ok).await;
        let good = s.fx.token("job-1", "user:alice", &[&s.id]);
        let other = s.fx.token("job-1", "user:alice", &["some-other-entry"]);
        let handle = plane.start(s.fx).await.expect("plane starts");
        let port = s.up.port();
        let bare = RawReq::get(&path(&s.id, "api.pub.test", port));
        let resp = send(handle.workload, bare).await.expect("response");
        assert_eq!(resp.status, 401, "{}", resp.text());
        assert_eq!(resp.text(), "missing capability token");
        let resp = send(handle.workload, ping(&s.id, "api.pub.test", port, &other))
            .await
            .expect("response");
        assert_eq!(resp.status, 403, "{}", resp.text());
        assert_eq!(resp.text(), "credential not authorized");
        assert_eq!(s.up.hits(), 0);
        let resp = send(handle.workload, ping(&s.id, "api.pub.test", port, &good))
            .await
            .expect("response");
        assert_eq!(resp.status, 200, "{}", resp.text());
        assert_eq!(s.up.hits(), 1);
    }
    .boxed()
}
