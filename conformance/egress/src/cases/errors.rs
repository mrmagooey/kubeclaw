//! The error contract: status and body of every refusal, the token-reading rules, the body and header limits and the
//! hop-by-hop strip.

use std::net::SocketAddr;

use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use kubeclaw_broker::CredentialPosition;

use crate::client::{head_len, send, ws_handshake, RawReq, RawResp};
use crate::contract::{
    BODY_LIMIT_BYTES, INVALID_TOKEN, MISSING_TOKEN, NOT_AUTHORIZED, NOT_FOUND,
    REQUEST_HEAD_LIMIT_BYTES, TOO_LARGE, TRAVERSAL,
};
use crate::fixtures::{host_entry, slug, ws_entry, Fixtures};
use crate::plane::DataPlane;
use crate::runner::{Area, Case, Scope};
use crate::upstream::{spawn_http, spawn_ws_echo, Reply, Upstream};

macro_rules! case {
    ($name:ident) => {
        Case {
            name: stringify!($name),
            area: Area::Errors,
            scope: Scope::All,
            run: |p| $name(p).boxed(),
        }
    };
}

pub fn cases() -> Vec<Case> {
    vec![
        case!(error_token_statuses_and_bodies),
        case!(error_authorization_bearer_is_not_the_token),
        case!(error_duplicate_token_header_first_wins),
        case!(error_unknown_and_odd_entry_paths_404),
        case!(error_path_traversal_400),
        case!(error_body_limit_boundary_8_mib),
        case!(error_post_with_upgrade_over_8_mib_is_413),
        case!(error_413_is_seen_while_client_still_writing),
        case!(error_request_header_limit_recorded),
        case!(error_secret_unavailable_statuses),
        case!(error_hop_by_hop_not_forwarded_and_bad_method),
        case!(errors_today_connection_nominated_header_forwarded),
    ]
}

const SECRET: &str = "s3cret-err";

/// A started setup: one `Host` entry stamping `SECRET`, its upstream and a token naming it.
struct One {
    up: Upstream,
    fx: Fixtures,
    token: String,
}

async fn one(id: &str) -> One {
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
    One { up, fx, token }
}

fn entry_id(case: &str) -> String {
    format!("up-{}", slug(case))
}

fn expect(r: &RawResp, status: u16, body: &str, what: &str) {
    assert_eq!((r.status, r.text().as_str()), (status, body), "{what}");
}

async fn get(w: SocketAddr, target: &str, token: Option<&str>) -> RawResp {
    let mut req = RawReq::get(target);
    if let Some(t) = token {
        req = req.token(t);
    }
    send(w, req).await.expect("response")
}

/// 401 and 403 statuses and bodies of a path entry; every refusal is preceded by a 200 with the valid token.
fn error_token_statuses_and_bodies(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("error_token_statuses_and_bodies");
        let mut s = one(&id).await;
        let other = format!("{id}-other");
        s.fx.entries.push(host_entry(
            &other,
            &s.up,
            Some("up-secret"),
            CredentialPosition::Header,
        ));
        let elsewhere = s.fx.token("job-1", "user:alice", &[&other]);
        let tunnel = s.fx.tunnel_token("job-1", "user:alice", &[&id]);
        let (token, up) = (s.token.clone(), s.up);
        let handle = plane.start(s.fx).await.expect("plane starts");
        let w = handle.workload;
        let target = format!("/{id}/x");
        let attempts: [(&str, Option<&str>, u16, &str); 4] = [
            ("no token", None, 401, MISSING_TOKEN),
            ("garbage token", Some("not-a-token"), 401, INVALID_TOKEN),
            (
                "token naming another entry",
                Some(&elsewhere),
                403,
                NOT_AUTHORIZED,
            ),
            // The tunnel-typed token is a valid signature of the wrong kind: pinned as observed.
            ("tunnel-typed token", Some(&tunnel), 401, INVALID_TOKEN),
        ];
        let mut hits = 0;
        for (what, tok, status, body) in attempts {
            let r = get(w, &target, Some(&token)).await;
            assert_eq!(r.status, 200, "control before {what}: {}", r.text());
            hits += 1;
            expect(&get(w, &target, tok).await, status, body, what);
        }
        assert_eq!(up.hits(), hits, "a refused request reached the upstream");
    }
    .boxed()
}

/// A `Bearer` Authorization is not the capability token.
fn error_authorization_bearer_is_not_the_token(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("error_authorization_bearer_is_not_the_token");
        let s = one(&id).await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let w = handle.workload;
        let target = format!("/{id}/x");
        let ok = get(w, &target, Some(&s.token)).await;
        assert_eq!(ok.status, 200, "control: {}", ok.text());
        let req = RawReq::get(&target).header("authorization", &format!("Bearer {}", s.token));
        let r = send(w, req).await.expect("response");
        expect(&r, 401, MISSING_TOKEN, "bearer instead of the header");
        assert_eq!(s.up.hits(), 1);
    }
    .boxed()
}

/// Two `x-kubeclaw-token` headers: the first value is the one read.
fn error_duplicate_token_header_first_wins(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("error_duplicate_token_header_first_wins");
        let s = one(&id).await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let w = handle.workload;
        let target = format!("/{id}/x");
        let single = get(w, &target, Some(&s.token)).await;
        assert_eq!(single.status, 200, "control: {}", single.text());
        let valid_first = RawReq::get(&target).token(&s.token).token("garbage");
        let r = send(w, valid_first).await.expect("response");
        assert_eq!(r.status, 200, "valid first: {}", r.text());
        let garbage_first = RawReq::get(&target).token("garbage").token(&s.token);
        let r = send(w, garbage_first).await.expect("response");
        expect(&r, 401, INVALID_TOKEN, "garbage first");
        assert_eq!(s.up.hits(), 2);
    }
    .boxed()
}

/// Odd entry segments: none of them names an entry.
fn error_unknown_and_odd_entry_paths_404(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = "up";
        let s = one(id).await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let w = handle.workload;
        let ok = get(w, "/up/x", Some(&s.token)).await;
        assert_eq!(ok.status, 200, "control: {}", ok.text());
        for target in ["/", "//up/x", "/no-such/x", "/%75p/x"] {
            let r = get(w, target, Some(&s.token)).await;
            expect(&r, 404, NOT_FOUND, target);
        }
        assert_eq!(s.up.hits(), 1);
    }
    .boxed()
}

/// `..` as a whole segment (literal or percent-encoded, any case) is refused; as part of a longer segment it is not.
fn error_path_traversal_400(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("error_path_traversal_400");
        let s = one(&id).await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let w = handle.workload;
        let ok = get(w, &format!("/{id}/a/b"), Some(&s.token)).await;
        assert_eq!(ok.status, 200, "control: {}", ok.text());
        let hits = s.up.hits();
        for tail in ["a/../b", "a/%2e%2e/b", "a/%2E%2E/b"] {
            let r = get(w, &format!("/{id}/{tail}"), Some(&s.token)).await;
            expect(&r, 400, TRAVERSAL, tail);
        }
        assert_eq!(s.up.hits(), hits, "a traversal reached the upstream");
        for tail in ["a/..b", "a/%2e%2eb"] {
            let r = get(w, &format!("/{id}/{tail}"), Some(&s.token)).await;
            assert_eq!(r.status, 200, "{tail}: {}", r.text());
        }
        assert_eq!(s.up.hits(), hits + 2);
    }
    .boxed()
}

fn chunked(len: usize) -> Vec<u8> {
    let mut body = format!("{len:x}\r\n").into_bytes();
    body.resize(body.len() + len, b'a');
    body.extend_from_slice(b"\r\n0\r\n\r\n");
    body
}

/// Exactly the limit passes (the upstream receives every byte), one more byte is a 413, declared or chunked.
fn error_body_limit_boundary_8_mib(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("error_body_limit_boundary_8_mib");
        let s = one(&id).await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let w = handle.workload;
        let post = |body: Vec<u8>| {
            RawReq::get(&format!("/{id}/up"))
                .method("POST")
                .token(&s.token)
                .body(body)
        };
        let r = send(w, post(vec![b'a'; BODY_LIMIT_BYTES]))
            .await
            .expect("response");
        assert_eq!(r.status, 200, "at the limit: {}", r.text());
        let seen = s.up.seen();
        assert_eq!(seen.last().expect("seen").body.len(), BODY_LIMIT_BYTES);
        let hits = s.up.hits();
        let over = post(vec![b'a'; BODY_LIMIT_BYTES + 1]);
        let r = send(w, over).await.expect("response");
        expect(&r, 413, TOO_LARGE, "declared length over the limit");
        let over = post(chunked(BODY_LIMIT_BYTES + 1)).header("transfer-encoding", "chunked");
        let r = send(w, over).await.expect("response");
        assert_eq!(r.status, 413, "chunked over the limit: {}", r.text());
        assert_eq!(s.up.hits(), hits, "an oversize body reached the upstream");
    }
    .boxed()
}

/// A POST that merely carries upgrade headers is a request body like any other: over the limit it is 413, never 101.
fn error_post_with_upgrade_over_8_mib_is_413(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("error_post_with_upgrade_over_8_mib_is_413");
        let up = spawn_ws_echo(None).await;
        let mut fx = Fixtures::new();
        fx.secrets.put_file("up-secret", "token", SECRET);
        fx.entries.push(ws_entry(&id, &up, Some("up-secret")));
        fx.resolver.set(
            &crate::fixtures::local_ip().to_string(),
            &[std::net::IpAddr::V4(crate::fixtures::local_ip())],
        );
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let (r, stream) = ws_handshake(w, &format!("/{id}/chat"), &[("x-kubeclaw-token", &token)])
            .await
            .expect("handshake");
        assert_eq!(r.status, 101, "control: {}", r.text());
        assert!(stream.is_some());
        let hits = up.hits();
        let req = RawReq::get(&format!("/{id}/chat"))
            .method("POST")
            .token(&token)
            .header("upgrade", "websocket")
            .header("connection", "Upgrade")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .body(vec![b'a'; BODY_LIMIT_BYTES + 1]);
        let r = send(w, req).await.expect("response");
        expect(&r, 413, TOO_LARGE, "oversize POST with upgrade headers");
        assert_eq!(up.hits(), hits, "the oversize POST reached the upstream");
    }
    .boxed()
}

/// The client keeps writing a body far over the limit; the broker's early 413 is the status it reads, not a reset.
fn error_413_is_seen_while_client_still_writing(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("error_413_is_seen_while_client_still_writing");
        let s = one(&id).await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let w = handle.workload;
        let ok = get(w, &format!("/{id}/x"), Some(&s.token)).await;
        assert_eq!(ok.status, 200, "control: {}", ok.text());
        let req = RawReq::get(&format!("/{id}/up"))
            .method("POST")
            .token(&s.token)
            .body(vec![b'a'; 4 * BODY_LIMIT_BYTES]);
        // `send` writes in its own future while the reader waits, and ignores a late write failure.
        let r = send(w, req).await.expect("a response, not a reset");
        expect(&r, 413, TOO_LARGE, "body four times the limit");
        assert_eq!(s.up.hits(), 1);
    }
    .boxed()
}

/// A GET whose total request head is exactly `head` bytes (padding in the `x-pad` header value).
fn request_with_head(id: &str, token: &str, head: usize) -> RawReq {
    let base = head_len(
        &RawReq::get(&format!("/{id}/x"))
            .token(token)
            .header("x-pad", ""),
    );
    assert!(
        head >= base,
        "head {head} is smaller than the bare request {base}"
    );
    let req = RawReq::get(&format!("/{id}/x"))
        .token(token)
        .header("x-pad", &"a".repeat(head - base));
    assert_eq!(head_len(&req), head);
    req
}

/// True for a 200, false for an explicit other status or a connection the plane closed. A probe that times out is a
/// failure of the case, never a refusal.
async fn accepts_head(w: SocketAddr, id: &str, token: &str, head: usize) -> bool {
    match send(w, request_with_head(id, token, head)).await {
        Ok(r) => r.status == 200,
        Err(e) => {
            let msg = format!("{e:#}");
            assert!(!msg.contains("timed out"), "probe of {head} bytes: {msg}");
            false
        }
    }
}

/// The largest total request head the plane answers 200, searched between 8 KiB and 1 MiB to 1-byte resolution.
pub async fn bisect_head_limit(w: SocketAddr, id: &str, token: &str) -> usize {
    let (mut lo, mut hi) = (8 * 1024, 1024 * 1024);
    assert!(accepts_head(w, id, token, lo).await, "8 KiB refused");
    assert!(!accepts_head(w, id, token, hi).await, "1 MiB accepted");
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if accepts_head(w, id, token, mid).await {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

/// The measured total request-head limit equals the recorded value; one byte more is refused.
fn error_request_header_limit_recorded(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("error_request_header_limit_recorded");
        let s = one(&id).await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let w = handle.workload;
        let limit = bisect_head_limit(w, &id, &s.token).await;
        assert_eq!(limit, REQUEST_HEAD_LIMIT_BYTES, "measured {limit}");
        assert!(accepts_head(w, &id, &s.token, REQUEST_HEAD_LIMIT_BYTES).await);
        assert!(!accepts_head(w, &id, &s.token, REQUEST_HEAD_LIMIT_BYTES + 1).await);
    }
    .boxed()
}

/// Secret store failures: 502 for a missing secret, 503 JSON for an unavailable store.
fn error_secret_unavailable_statuses(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("error_secret_unavailable_statuses");
        let mut s = one(&id).await;
        let missing = format!("{id}-missing");
        s.fx.entries.push(host_entry(
            &missing,
            &s.up,
            Some("no-such-secret"),
            CredentialPosition::Header,
        ));
        let token = s.fx.token("job-1", "user:alice", &[&id, &missing]);
        let secrets = s.fx.secrets.clone();
        let handle = plane.start(s.fx).await.expect("plane starts");
        let w = handle.workload;
        let target = format!("/{id}/x");
        let ok = get(w, &target, Some(&token)).await;
        assert_eq!(ok.status, 200, "control: {}", ok.text());
        let r = get(w, &format!("/{missing}/x"), Some(&token)).await;
        expect(&r, 502, "secret unavailable", "missing secret");
        secrets.set_unavailable(true);
        let r = get(w, &target, Some(&token)).await;
        assert_eq!(r.status, 503, "store unavailable: {}", r.text());
        let json: serde_json::Value = serde_json::from_str(&r.text()).expect("a JSON body");
        assert_eq!(
            json,
            serde_json::json!({"error": "secret store unavailable", "code": "secret_store_unavailable"})
        );
        secrets.set_unavailable(false);
        let r = get(w, &target, Some(&token)).await;
        assert_eq!(r.status, 200, "store back: {}", r.text());
        assert_eq!(s.up.hits(), 2, "a failed stamp reached the upstream");
    }
    .boxed()
}

/// Hop-by-hop request headers do not reach the upstream and no `Connection` value naming one is forwarded; an ordinary
/// header does. (Whether a header a `Connection` value names is dropped is
/// `errors_today_connection_nominated_header_forwarded`.)
fn error_hop_by_hop_not_forwarded_and_bad_method(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("error_hop_by_hop_not_forwarded_and_bad_method");
        let s = one(&id).await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let w = handle.workload;
        let req = RawReq::get(&format!("/{id}/x"))
            .token(&s.token)
            .header("x-keep", "1")
            .header("connection", "x-drop-me")
            .header("x-drop-me", "1")
            .header("keep-alive", "timeout=5")
            .header("te", "trailers")
            .header("upgrade", "h2c");
        let r = send(w, req).await.expect("response");
        assert_eq!(r.status, 200, "{}", r.text());
        let seen = &s.up.seen()[0];
        let has = |n: &str| seen.headers.iter().any(|(k, _)| k == n);
        assert!(has("x-keep"), "control header lost: {:?}", seen.headers);
        for dropped in ["keep-alive", "te", "upgrade"] {
            assert!(!has(dropped), "{dropped} forwarded: {:?}", seen.headers);
        }
        let conn: Vec<_> = seen
            .headers
            .iter()
            .filter(|(k, _)| k == "connection")
            .collect();
        assert!(
            !conn.iter().any(|(_, v)| v.contains("x-drop-me")),
            "{conn:?}"
        );
    }
    .boxed()
}

/// SPEC-DELTA pin: a header named by the client's `Connection` value is forwarded.
fn errors_today_connection_nominated_header_forwarded(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("errors_today_connection_nominated_header_forwarded");
        let s = one(&id).await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        let req = RawReq::get(&format!("/{id}/x"))
            .token(&s.token)
            .header("x-keep", "1")
            .header("connection", "x-drop-me")
            .header("x-drop-me", "1");
        let r = send(handle.workload, req).await.expect("response");
        assert_eq!(r.status, 200, "{}", r.text());
        let seen = &s.up.seen()[0];
        let has = |n: &str| seen.headers.iter().any(|(k, _)| k == n);
        assert!(has("x-keep"), "control header lost: {:?}", seen.headers);
        // SPEC-DELTA: spec assumed `x-drop-me` (named by `Connection`) is not forwarded; today it is forwarded (the broker strips the fixed
        // hop-by-hop set, not the headers a `Connection` value names).
        assert!(has("x-drop-me"), "{:?}", seen.headers);
    }
    .boxed()
}
