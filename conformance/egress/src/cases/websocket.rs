//! WebSocket upgrades on `Host` entries: stamping, the 101 header allow-list, refusals, destination policy, the cap and
//! the idle timeout.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use kubeclaw_broker::{CatalogEntry, Destination};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

use crate::client::{send_raw, ws_echo_roundtrip, ws_handshake, RawResp};
use crate::contract::WS_CAP;
use crate::fixtures::{local_ip, slug, tunnel_entry, ws_entry, Fixtures};
use crate::plane::{wait_audit, wait_event_matching, DataPlane, WAIT};
use crate::runner::{Area, Case, Scope};
use crate::upstream::{spawn_ws_echo, Blackhole, Upstream};

macro_rules! case {
    ($name:ident) => {
        Case {
            name: stringify!($name),
            area: Area::WebSocket,
            scope: Scope::All,
            run: |p| $name(p).boxed(),
        }
    };
}

pub fn cases() -> Vec<Case> {
    vec![
        case!(ws_upgrade_echo_and_stamping),
        case!(ws_101_response_headers_allow_list),
        case!(ws_refusals),
        case!(websocket_handshake_chunked_body_is_refused),
        case!(websocket_routing_headers_stripped),
        case!(ws_destination_policy),
        case!(ws_cap_8_per_entry_and_release),
        case!(ws_idle_and_close_audit),
        case!(websocket_today_101_carries_date),
        case!(websocket_today_cluster_local_loopback_dialled),
        case!(ws_slow_dial_failure_is_dial_failed),
    ]
}

const TOKEN: &str = "x-kubeclaw-token";
const SECRET: &str = "s3cret-ws";

fn local() -> IpAddr {
    IpAddr::V4(local_ip())
}

/// A WebSocket entry dialling `host` (a name the resolver maps) on `up`'s port.
fn named_ws_entry(id: &str, host: &str, up: &Upstream, secret: Option<&str>) -> CatalogEntry {
    let mut e = ws_entry(id, up, secret);
    e.destination = Destination::Host {
        host: host.to_string(),
        port: up.port(),
    };
    e
}

/// One WebSocket entry with a stamped secret, and its id.
pub(super) fn ws_fixtures(case: &str, up: &Upstream) -> (Fixtures, String) {
    let mut fx = Fixtures::new();
    let id = format!("ws-{}", slug(case));
    fx.secrets.put_file("up-secret", "token", SECRET);
    fx.entries.push(ws_entry(&id, up, Some("up-secret")));
    // `ws_entry` dials this host's address as a literal; the plane resolves it through the injected resolver too.
    fx.resolver.set(&local_ip().to_string(), &[local()]);
    (fx, id)
}

/// A handshake that must be answered 101; the stream is returned.
pub(super) async fn open(w: SocketAddr, id: &str, token: &str, what: &str) -> TcpStream {
    let (resp, stream) = ws_handshake(w, &format!("/{id}/chat"), &[(TOKEN, token)])
        .await
        .unwrap_or_else(|e| panic!("{what}: {e}"));
    assert_eq!(resp.status, 101, "{what}: {}", resp.text());
    stream.unwrap_or_else(|| panic!("{what}: 101 without a stream"))
}

/// A handshake that must NOT be upgraded; returns the refusal.
pub(super) async fn refused(
    w: SocketAddr,
    target: &str,
    headers: &[(&str, &str)],
    what: &str,
) -> RawResp {
    let (resp, stream) = ws_handshake(w, target, headers)
        .await
        .unwrap_or_else(|e| panic!("{what}: {e}"));
    assert!(stream.is_none(), "{what}: unexpectedly upgraded");
    resp
}

fn header_of<'a>(seen: &'a crate::upstream::Seen, name: &str) -> Vec<&'a str> {
    seen.headers
        .iter()
        .filter(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
        .collect()
}

/// The upgrade works end to end: the 101 carries exactly the upgrade headers, text echoes, and the upstream sees the
/// stamped credential and neither the capability token nor the workload's own `authorization`.
fn ws_upgrade_echo_and_stamping(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_ws_echo(None).await;
        let (fx, id) = ws_fixtures("ws_upgrade_echo_and_stamping", &up);
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let (resp, stream) = ws_handshake(
            handle.workload,
            &format!("/{id}/chat?room=1"),
            &[(TOKEN, &token), ("authorization", "Bearer workload-own")],
        )
        .await
        .expect("handshake");
        assert_eq!(resp.status, 101, "{}", resp.text());
        let mut stream = stream.expect("stream");
        let allowed = [
            "upgrade",
            "connection",
            "sec-websocket-accept",
            "sec-websocket-protocol",
            "sec-websocket-extensions",
        ];
        let names: Vec<String> = resp
            .headers
            .iter()
            .map(|(k, _)| k.to_ascii_lowercase())
            .collect();
        for must in ["upgrade", "connection", "sec-websocket-accept"] {
            assert!(names.iter().any(|n| n == must), "{must} missing: {names:?}");
        }
        // `date` is ignored here: `websocket_today_101_carries_date` pins it.
        for n in names.iter().filter(|n| *n != "date") {
            // The upstream sent neither protocol nor extensions, so those two are not expected either.
            assert!(
                allowed[..3].contains(&n.as_str()),
                "unexpected 101 header {n}: {names:?}"
            );
        }
        assert_eq!(ws_echo_roundtrip(&mut stream, "hi").await.unwrap(), "hi");
        let seen = up.seen();
        assert_eq!(seen.len(), 1, "{seen:?}");
        let s = &seen[0];
        assert_eq!(s.method, "GET");
        assert!(s.target.ends_with("/chat?room=1"), "target {}", s.target);
        assert_eq!(
            header_of(s, "authorization"),
            vec![format!("Bearer {SECRET}").as_str()],
            "{:?}",
            s.headers
        );
        assert!(header_of(s, TOKEN).is_empty(), "{:?}", s.headers);
        assert!(!s.headers.iter().any(|(_, v)| v.contains("workload-own")));
        assert!(!s.headers.iter().any(|(_, v)| v.contains(&token)));
    }
    .boxed()
}

/// R10: the upstream handshake carries none of the client's `x-envoy-*`, `x-kubeclaw-cluster` or `x-kubeclaw-slot` headers nor a header its
/// `Connection` value names; the upgrade still works and a control header passes.
fn websocket_routing_headers_stripped(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_ws_echo(None).await;
        let (fx, id) = ws_fixtures("websocket_routing_headers_stripped", &up);
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let (resp, stream) = ws_handshake(
            handle.workload,
            &format!("/{id}/chat"),
            &[
                (TOKEN, &token),
                ("x-kubeclaw-cluster", "other"),
                ("x-kubeclaw-slot", "x"),
                ("x-envoy-original-dst-host", "127.0.0.1:1"),
                ("x-kubeclaw-anything", "1"),
                ("x-envoy-foo", "1"),
                ("x-nominated", "1"),
                ("x-keep", "1"),
                ("connection", "x-nominated"),
            ],
        )
        .await
        .expect("handshake");
        assert_eq!(resp.status, 101, "{}", resp.text());
        let mut stream = stream.expect("stream");
        assert_eq!(ws_echo_roundtrip(&mut stream, "hi").await.unwrap(), "hi");
        let seen = up.seen();
        assert_eq!(seen.len(), 1, "{seen:?}");
        let s = &seen[0];
        for name in [
            "x-kubeclaw-cluster",
            "x-kubeclaw-slot",
            "x-envoy-original-dst-host",
            "x-envoy-foo",
            "x-nominated",
        ] {
            assert!(header_of(s, name).is_empty(), "{name}: {:?}", s.headers);
        }
        assert_eq!(
            header_of(s, "x-kubeclaw-anything"),
            vec!["1"],
            "{:?}",
            s.headers
        );
        assert_eq!(header_of(s, "x-keep"), vec!["1"], "{:?}", s.headers);
    }
    .boxed()
}

/// Only the five upgrade headers cross back on a 101: an extra upstream header does not.
fn ws_101_response_headers_allow_list(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_ws_echo(Some(("x-leak", "1"))).await;
        let (fx, id) = ws_fixtures("ws_101_response_headers_allow_list", &up);
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let (resp, stream) =
            ws_handshake(handle.workload, &format!("/{id}/chat"), &[(TOKEN, &token)])
                .await
                .expect("handshake");
        assert_eq!(resp.status, 101, "{}", resp.text());
        assert!(stream.is_some());
        // Control: the upstream really sent `x-leak: 1` on its own 101, so its absence below is not vacuous.
        let (direct, direct_stream) = ws_handshake(up.addr, "/chat", &[])
            .await
            .expect("direct handshake");
        assert_eq!(direct.status, 101, "{}", direct.text());
        assert!(direct_stream.is_some());
        assert_eq!(direct.header("x-leak"), Some("1"), "{:?}", direct.headers);
        assert!(
            resp.header("x-leak").is_none(),
            "x-leak leaked: {:?}",
            resp.headers
        );
        assert!(resp.header("sec-websocket-accept").is_some());
    }
    .boxed()
}

/// Every refusal is preceded by a 101 on the same entry with the same token, so the refusal is the only variable.
fn ws_refusals(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_ws_echo(None).await;
        let (mut fx, id) = ws_fixtures("ws_refusals", &up);
        let plain_id = format!("{id}-plain");
        let mut plain = ws_entry(&plain_id, &up, Some("up-secret"));
        plain.websocket = false;
        fx.entries.push(plain);
        let tun_id = format!("{id}-tun");
        let mut tun = tunnel_entry(&tun_id, "tun.test", up.port());
        tun.websocket = true;
        fx.entries.push(tun);
        let good = fx.token("job-1", "user:alice", &[&id, &plain_id, &tun_id]);
        let elsewhere = fx.token("job-1", "user:alice", &[&plain_id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let target = format!("/{id}/chat");
        let cl5 = ("content-length", "5");
        struct Refusal<'a> {
            what: &'a str,
            target: String,
            headers: Vec<(&'a str, &'a str)>,
            status: u16,
            body: Option<&'a str>,
        }
        let cases = vec![
            Refusal {
                what: "missing token",
                target: target.clone(),
                headers: vec![],
                status: 401,
                body: Some("missing capability token"),
            },
            Refusal {
                what: "entry not named by the token",
                target: target.clone(),
                headers: vec![(TOKEN, &elsewhere)],
                status: 403,
                body: Some("credential not authorized"),
            },
            Refusal {
                what: "entry without websocket: true",
                target: format!("/{plain_id}/chat"),
                headers: vec![(TOKEN, &good)],
                status: 403,
                body: Some("destination not allowed"),
            },
            Refusal {
                what: "non-Host entry",
                target: format!("/{tun_id}/chat"),
                headers: vec![(TOKEN, &good)],
                status: 403,
                body: Some("destination not allowed"),
            },
            Refusal {
                what: "unknown entry",
                target: "/no-such-entry/chat".to_string(),
                headers: vec![(TOKEN, &good)],
                status: 404,
                body: Some("no catalog entry for this path"),
            },
            Refusal {
                what: "handshake carrying a body",
                target: target.clone(),
                headers: vec![(TOKEN, &good), cl5],
                status: 400,
                body: Some("websocket handshake must not carry a body"),
            },
        ];
        let mut controls = 0;
        for c in cases {
            drop(open(w, &id, &good, &format!("control before {}", c.what)).await);
            controls += 1;
            let r = refused(w, &c.target, &c.headers, c.what).await;
            assert_eq!(r.status, c.status, "{}: {}", c.what, r.text());
            if let Some(b) = c.body {
                assert_eq!(r.text(), b, "{}", c.what);
            }
        }
        assert_eq!(
            up.hits(),
            controls,
            "a refused handshake reached the upstream"
        );
    }
    .boxed()
}

/// A handshake that announces a chunked body (and sends one) is refused like one that announces a content-length: the
/// Rust plane refuses any `transfer-encoding` before it dials. A control handshake on the same entry is upgraded first.
fn websocket_handshake_chunked_body_is_refused(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_ws_echo(None).await;
        let (fx, id) = ws_fixtures("websocket_handshake_chunked_body_is_refused", &up);
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        drop(open(handle.workload, &id, &token, "control").await);
        let raw = format!(
            "GET /{id}/chat HTTP/1.1\r\nhost: broker\r\nupgrade: websocket\r\nconnection: upgrade\r\nsec-websocket-version: 13\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n{TOKEN}: {token}\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
        );
        let r = send_raw(handle.workload, raw.as_bytes())
            .await
            .expect("response");
        assert_eq!(
            (r.status, r.text().as_str()),
            (400, "websocket handshake must not carry a body")
        );
        assert_eq!(up.hits(), 1, "a refused handshake reached the upstream");
    }
    .boxed()
}

/// Destination policy of the WebSocket dial: a name resolving to loopback is refused and a mixed answer fails whole. The
/// DNS answer switches only after a 101 control. (The `.svc.cluster.local` exemption is pinned by
/// `websocket_today_cluster_local_loopback_dialled`.)
fn ws_destination_policy(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_ws_echo(None).await;
        let (mut fx, base) = ws_fixtures("ws_destination_policy", &up);
        let loop_id = format!("{base}-loop");
        let mixed_id = format!("{base}-mixed");
        for (id, host) in [(&loop_id, "loop.test"), (&mixed_id, "mixed.test")] {
            fx.entries
                .push(named_ws_entry(id, host, &up, Some("up-secret")));
            fx.resolver.set(host, &[local()]);
        }
        let token = fx.token("job-1", "user:alice", &[&loop_id, &mixed_id]);
        let resolver = fx.resolver.clone();
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        for id in [&loop_id, &mixed_id] {
            let mut s = open(w, id, &token, &format!("control {id}")).await;
            assert_eq!(ws_echo_roundtrip(&mut s, "ok").await.unwrap(), "ok");
        }
        let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        resolver.set("loop.test", &[lo]);
        resolver.set("mixed.test", &[local(), lo]);

        let hits = up.hits();
        let r = refused(
            w,
            &format!("/{loop_id}/chat"),
            &[(TOKEN, &token)],
            "name mapped to loopback",
        )
        .await;
        assert_eq!(
            (r.status, r.text().as_str()),
            (403, "destination not allowed")
        );
        assert_eq!(up.hits(), hits, "a refused dial reached the upstream");
        let r = refused(
            w,
            &format!("/{mixed_id}/chat"),
            &[(TOKEN, &token)],
            "mixed answer",
        )
        .await;
        assert_eq!(
            (r.status, r.text().as_str()),
            (403, "destination not allowed")
        );
        assert_eq!(up.hits(), hits, "a refused dial reached the upstream");
    }
    .boxed()
}

/// SPEC-DELTA pin: the broker's own 101 carries a `date` header.
fn websocket_today_101_carries_date(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_ws_echo(None).await;
        let (fx, id) = ws_fixtures("websocket_today_101_carries_date", &up);
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let (resp, stream) =
            ws_handshake(handle.workload, &format!("/{id}/chat"), &[(TOKEN, &token)])
                .await
                .expect("handshake");
        // Control: the handshake upgrades.
        assert_eq!(resp.status, 101, "{}", resp.text());
        assert!(stream.is_some());
        // SPEC-DELTA: spec assumed only the allow-listed upgrade headers; today also `date` (hyper's server adds it to the
        // broker's own 101; it is not relayed from the upstream).
        assert!(resp.header("date").is_some(), "{:?}", resp.headers);
    }
    .boxed()
}

/// SPEC-DELTA pin: a `.svc.cluster.local` name that resolves to loopback is dialled (the deny-list exemption).
fn websocket_today_cluster_local_loopback_dialled(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_ws_echo(None).await;
        let (mut fx, base) = ws_fixtures("websocket_today_cluster_local_loopback_dialled", &up);
        let cluster_id = format!("{base}-cluster");
        let host = "x.ns.svc.cluster.local";
        fx.entries
            .push(named_ws_entry(&cluster_id, host, &up, Some("up-secret")));
        fx.resolver.set(host, &[local()]);
        let token = fx.token("job-1", "user:alice", &[&cluster_id]);
        let resolver = fx.resolver.clone();
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let mut s = open(w, &cluster_id, &token, "control").await;
        assert_eq!(ws_echo_roundtrip(&mut s, "ok").await.unwrap(), "ok");
        resolver.set(host, &[IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        let hits = up.hits();
        // SPEC-DELTA: spec 4.5 variant 3 assumed 403 destination not allowed (every denied address fails the attempt); today 101
        // (the `.svc.cluster.local` exemption skips the IPv4 deny-list, so loopback is dialled).
        let mut s = open(
            w,
            &cluster_id,
            &token,
            "cluster-local name mapped to loopback",
        )
        .await;
        assert_eq!(ws_echo_roundtrip(&mut s, "lo").await.unwrap(), "lo");
        assert_eq!(
            up.hits(),
            hits + 1,
            "the loopback dial reached the upstream"
        );
    }
    .boxed()
}

/// Opens `n` pipes on `id`.
pub(super) async fn open_n(w: SocketAddr, id: &str, token: &str, n: usize) -> Vec<TcpStream> {
    let mut v = Vec::new();
    for i in 0..n {
        v.push(open(w, id, token, &format!("pipe {i}")).await);
    }
    v
}

/// Eight pipes per entry, then a 503 until one closes; another entry has its own count.
fn ws_cap_8_per_entry_and_release(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        assert_eq!(WS_CAP, kubeclaw_broker::connect::MAX_TUNNELS_PER_ENTRY);
        assert_eq!(WS_CAP, 8);
        let up = spawn_ws_echo(None).await;
        let (mut fx, id) = ws_fixtures("ws_cap_8_per_entry_and_release", &up);
        let other_id = format!("{id}-other");
        fx.entries.push(ws_entry(&other_id, &up, Some("up-secret")));
        let token = fx.token("job-1", "user:alice", &[&id, &other_id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let obs = handle.obs.clone();
        let mut pipes = open_n(w, &id, &token, WS_CAP).await;
        let r = refused(w, &format!("/{id}/chat"), &[(TOKEN, &token)], "ninth pipe").await;
        assert_eq!(r.status, 503, "{}", r.text());
        assert_eq!(r.text(), "too many open websocket pipes for this entry");
        let hit = wait_event_matching(obs.as_ref(), &id, |e| e.reason == "cap_reached").await;
        assert!(hit.is_some(), "no cap_reached event: {:?}", obs.events(&id));
        pipes.pop();
        let mut released = false;
        let deadline = tokio::time::Instant::now() + WAIT;
        while tokio::time::Instant::now() < deadline {
            let (resp, stream) = ws_handshake(w, &format!("/{id}/chat"), &[(TOKEN, &token)])
                .await
                .expect("handshake");
            if resp.status == 101 {
                pipes.extend(stream);
                released = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(released, "a closed pipe did not release its slot");
        pipes.push(open(w, &other_id, &token, "a different entry still opens").await);
    }
    .boxed()
}

/// With a 1 s idle timeout an idle pipe is closed; the audit has `event=ws` lines for the allowed and the denied attempt
/// and an `event=close` line.
fn ws_idle_and_close_audit(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_ws_echo(None).await;
        let (mut fx, id) = ws_fixtures("ws_idle_and_close_audit", &up);
        fx.idle_timeout = Duration::from_secs(1);
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let obs = handle.obs.clone();
        let mut idle = open(w, &id, &token, "idle pipe").await;
        let mut buf = [0u8; 1];
        let n = tokio::time::timeout(WAIT, idle.read(&mut buf))
            .await
            .expect("idle pipe not closed within WAIT");
        assert!(matches!(n, Ok(0) | Err(_)), "read {n:?}");
        let r = refused(w, &format!("/{id}/chat"), &[], "missing token").await;
        assert_eq!(r.status, 401);
        let ws_line = |decision: &str| {
            obs.audit_lines(&id).into_iter().any(|l| {
                l.starts_with("kubeclaw-broker: tunnel_audit event=ws ")
                    && l.contains(&format!(" decision={decision} "))
            })
        };
        assert!(
            wait_audit(obs.as_ref(), &id, "event=close").await.is_some(),
            "no close audit line"
        );
        assert!(ws_line("allowed"), "{:?}", obs.audit_lines(&id));
        assert!(ws_line("denied"), "{:?}", obs.audit_lines(&id));
    }
    .boxed()
}

/// A WebSocket whose dial hangs for more than the access-log flush of the Envoy plane and then fails is one
/// `denied dial_failed` line, one event and one `upstream_error` request: never an `allowed` line or an `ok` request.
fn ws_slow_dial_failure_is_dial_failed(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let mut hole = Blackhole::new().await;
        let hole_port = hole.port();
        let up = spawn_ws_echo(None).await;
        let (mut fx, id) = ws_fixtures("ws_slow_dial_failure_is_dial_failed", &up);
        let slow_id = format!("{id}-slow");
        let mut slow = ws_entry(&slow_id, &up, Some("up-secret"));
        slow.destination = Destination::Host {
            host: local_ip().to_string(),
            port: hole_port,
        };
        fx.entries.push(slow);
        let token = fx.token("job-1", "user:alice", &[&id, &slow_id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let (w, obs) = (handle.workload, handle.obs.clone());
        drop(open(w, &id, &token, "control").await);
        let started = std::time::Instant::now();
        let target = format!("/{slow_id}/chat");
        let client =
            tokio::spawn(async move { ws_handshake(w, &target, &[(TOKEN, &token)]).await });
        tokio::time::sleep(super::connect::SLOW_DIAL).await;
        hole.release();
        let (resp, stream) = client.await.expect("join").expect("handshake answered");
        assert!(
            started.elapsed() >= Duration::from_secs(2),
            "the dial was not slow"
        );
        assert!(stream.is_none());
        assert_eq!(resp.status, 502, "{}", resp.text());
        super::connect::assert_pending_periodic_seen(obs.as_ref(), &format!(":{hole_port}")).await;
        let line = wait_audit(obs.as_ref(), &slow_id, "decision=denied reason=dial_failed").await;
        assert!(line.is_some(), "{:?}", obs.audit_lines(&slow_id));
        let lines = obs.audit_lines(&slow_id);
        assert!(
            !lines.iter().any(|l| l.contains("decision=allowed")),
            "an unfinished dial was audited as established: {lines:?}"
        );
        let event =
            wait_event_matching(obs.as_ref(), &slow_id, |e| e.reason == "dial_failed").await;
        assert!(event.is_some(), "{:?}", obs.events(&slow_id));
        let series = |outcome: &str| {
            let s = format!(
                "kubeclaw_broker_requests_total{{entry=\"{slow_id}\",outcome=\"{outcome}\"}}"
            );
            super::observe::metric(&obs.metrics(), &s)
        };
        assert_eq!(series("upstream_error"), 1.0, "{}", obs.metrics());
        assert_eq!(series("ok"), 0.0, "counted as established");
    }
    .boxed()
}
