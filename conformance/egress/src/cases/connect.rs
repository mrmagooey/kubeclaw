//! CONNECT: tunnel entries, public/tcp entries, the concurrency caps, the idle timeout and `Proxy-Authorization`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::client::{connect_via, ConnectReply};
use crate::contract::{IDLE_SECS, PUBLIC_CONNECT_CAP, PUBLIC_CONNECT_DIAL_SECS, TUNNEL_CAP};
use crate::fixtures::{
    basic_proxy_auth, local_ip, public_entry, slug, tcp_entry, tunnel_entry, Fixtures,
};
use crate::plane::{wait_audit, wait_event_matching, DataPlane, Observe, WAIT};
use crate::runner::{Area, Case, Scope};
use crate::upstream::{closed_port, spawn_tcp_echo, Blackhole};

macro_rules! case {
    ($name:ident) => {
        Case {
            name: stringify!($name),
            area: Area::Connect,
            scope: Scope::All,
            run: |p| $name(p).boxed(),
        }
    };
}

pub fn cases() -> Vec<Case> {
    vec![
        case!(connect_tunnel_echo_and_close_audit),
        case!(connect_tunnel_refusals_are_empty_bodies),
        case!(connect_tunnel_ignores_proxy_authorization),
        case!(connect_public_credentials_and_precedence),
        case!(connect_public_407_and_refusals),
        case!(connect_tcp_literal_ip_cidr),
        case!(connect_caps_and_release),
        case!(connect_idle_timeout_closes_both_kinds),
        case!(connect_slow_dial_failure_is_dial_failed),
    ]
}

/// One refusal check: what, the CONNECT authority, the headers sent, the status wanted.
type Check<'a> = (&'a str, String, Vec<(&'a str, &'a str)>, u16);

const TOKEN: &str = "x-kubeclaw-token";
const PUB_HOST: &str = "api.pub.test";

fn local() -> IpAddr {
    IpAddr::V4(local_ip())
}

/// Sends `hello`, expects it echoed back.
async fn echo_roundtrip(stream: &mut tokio::net::TcpStream) {
    stream.write_all(b"hello").await.expect("write");
    let mut buf = [0u8; 5];
    tokio::time::timeout(WAIT, stream.read_exact(&mut buf))
        .await
        .expect("echo within WAIT")
        .expect("echo read");
    assert_eq!(&buf, b"hello");
}

/// Non-200 CONNECT replies carry no body: no bytes follow the head (EOF, or silence), and a `content-length` is 0.
pub(super) async fn assert_empty_body(mut reply: ConnectReply, what: &str) {
    if let Some((_, v)) = reply
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
    {
        assert_eq!(v.trim(), "0", "{what}: content-length");
    }
    let mut rest = Vec::new();
    let _ = tokio::time::timeout(
        Duration::from_millis(300),
        reply.stream.read_to_end(&mut rest),
    )
    .await;
    assert!(
        rest.is_empty(),
        "{what}: body {:?}",
        String::from_utf8_lossy(&rest)
    );
}

async fn status_of(addr: SocketAddr, authority: &str, headers: &[(&str, &str)], what: &str) -> u16 {
    let reply = connect_via(addr, authority, headers)
        .await
        .unwrap_or_else(|e| panic!("{what}: {e}"));
    let status = reply.status;
    if status != 200 {
        assert_empty_body(reply, what).await;
    }
    status
}

fn tunnels_active(obs: &dyn Observe) -> i64 {
    obs.metrics()
        .lines()
        .find_map(|l| l.strip_prefix("kubeclaw_broker_tunnels_active "))
        .and_then(|v| v.trim().parse().ok())
        .expect("kubeclaw_broker_tunnels_active in the metrics text")
}

async fn wait_tunnels_active(obs: &dyn Observe, want: i64) -> bool {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if tunnels_active(obs) == want {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// One tunnel entry dialling `tun.test` (mapped to this host) on the echo's port.
pub(super) fn tunnel_fixtures(case: &str, port: u16) -> (Fixtures, String) {
    let mut fx = Fixtures::new();
    let id = format!("tun-{}", slug(case));
    fx.entries.push(tunnel_entry(&id, "tun.test", port));
    fx.resolver.set("tun.test", &[local()]);
    (fx, id)
}

/// One open public entry for `api.pub.test` on `port`, the host mapped to this host.
fn public_fixtures(case: &str, port: u16) -> (Fixtures, String) {
    let mut fx = Fixtures::new();
    let id = format!("pub-{}", slug(case));
    fx.entries
        .push(public_entry(&id, &[PUB_HOST], &[port], true));
    fx.resolver.set(PUB_HOST, &[local()]);
    (fx, id)
}

/// A tunnel is a byte pipe: echo works, and closing it writes one close audit line with the byte counts and returns the
/// active-tunnels gauge to where it started.
fn connect_tunnel_echo_and_close_audit(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_tcp_echo().await;
        let (fx, id) = tunnel_fixtures("connect_tunnel_echo_and_close_audit", up.port());
        let token = fx.tunnel_token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let before = tunnels_active(handle.obs.as_ref());
        let authority = format!("tun.test:{}", up.port());
        let mut reply = connect_via(handle.workload, &authority, &[(TOKEN, &token)])
            .await
            .expect("connect");
        assert_eq!(reply.status, 200);
        echo_roundtrip(&mut reply.stream).await;
        assert!(
            wait_tunnels_active(handle.obs.as_ref(), before + 1).await,
            "gauge did not rise"
        );
        drop(reply);
        let line = wait_audit(handle.obs.as_ref(), &id, "event=close")
            .await
            .expect("a close audit line");
        for part in [
            "kubeclaw-broker: tunnel_audit event=close ",
            &format!(" entry={id} "),
            " bytes_sent=5 bytes_received=5 ",
            " decision=closed reason=-",
        ] {
            assert!(line.contains(part), "{part:?} missing in {line}");
        }
        assert!(
            wait_tunnels_active(handle.obs.as_ref(), before).await,
            "gauge did not return to {before}"
        );
    }
    .boxed()
}

/// Every refusal of a tunnel CONNECT is an empty body with its own status.
fn connect_tunnel_refusals_are_empty_bodies(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_tcp_echo().await;
        let (mut fx, id) = tunnel_fixtures("connect_tunnel_refusals_are_empty_bodies", up.port());
        let closed = closed_port();
        let loop_id = format!("{id}-loop");
        fx.entries
            .push(tunnel_entry(&loop_id, "loop.test", up.port()));
        fx.resolver.set("loop.test", &[local()]);
        let mixed_id = format!("{id}-mixed");
        fx.entries
            .push(tunnel_entry(&mixed_id, "mixed.test", up.port()));
        fx.resolver.set("mixed.test", &[local()]);
        let dead_id = format!("{id}-dead");
        fx.entries.push(tunnel_entry(&dead_id, "tun.test", closed));
        let good = fx.tunnel_token("job-1", "user:alice", &[&id]);
        let broker_typ = fx.token("job-1", "user:alice", &[&id]);
        let loop_tok = fx.tunnel_token("job-1", "user:alice", &[&loop_id]);
        let mixed_tok = fx.tunnel_token("job-1", "user:alice", &[&mixed_id]);
        let dead_tok = fx.tunnel_token("job-1", "user:alice", &[&dead_id]);
        let resolver = fx.resolver.clone();
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let auth = format!("tun.test:{}", up.port());
        for (authority, token) in [
            (auth.clone(), &good),
            (format!("loop.test:{}", up.port()), &loop_tok),
            (format!("mixed.test:{}", up.port()), &mixed_tok),
        ] {
            let mut reply = connect_via(w, &authority, &[(TOKEN, token)])
                .await
                .expect("control connect");
            assert_eq!(reply.status, 200, "control {authority}");
            echo_roundtrip(&mut reply.stream).await;
        }
        resolver.set("loop.test", &[IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        resolver.set("mixed.test", &[local(), IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        let cases: Vec<Check> = vec![
            ("no token", auth.clone(), vec![], 401),
            (
                "invalid token",
                auth.clone(),
                vec![(TOKEN, "not-a-jwt")],
                403,
            ),
            (
                "typ=broker token",
                auth.clone(),
                vec![(TOKEN, broker_typ.as_str())],
                403,
            ),
            (
                "token of another entry",
                auth.clone(),
                vec![(TOKEN, dead_tok.as_str())],
                403,
            ),
            (
                "dns to loopback",
                format!("loop.test:{}", up.port()),
                vec![(TOKEN, loop_tok.as_str())],
                403,
            ),
            (
                "mixed answer",
                format!("mixed.test:{}", up.port()),
                vec![(TOKEN, mixed_tok.as_str())],
                403,
            ),
            (
                "closed port",
                format!("tun.test:{closed}"),
                vec![(TOKEN, dead_tok.as_str())],
                502,
            ),
            (
                "authority without a port",
                "tun.test".to_string(),
                vec![(TOKEN, good.as_str())],
                400,
            ),
        ];
        for (what, authority, headers, want) in cases {
            let got = status_of(w, &authority, &headers, what).await;
            assert_eq!(got, want, "{what}");
        }
    }
    .boxed()
}

/// A tunnel entry's token travels in `x-kubeclaw-token` only: the same token as `Proxy-Authorization` is a 401, not a 407.
fn connect_tunnel_ignores_proxy_authorization(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_tcp_echo().await;
        let (fx, id) = tunnel_fixtures("connect_tunnel_ignores_proxy_authorization", up.port());
        let token = fx.tunnel_token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let authority = format!("tun.test:{}", up.port());
        let basic = basic_proxy_auth("anything", &token);
        let got = status_of(
            handle.workload,
            &authority,
            &[("proxy-authorization", &basic)],
            "proxy-authorization only",
        )
        .await;
        assert_eq!(got, 401);
        let reply = connect_via(handle.workload, &authority, &[(TOKEN, &token)])
            .await
            .expect("connect");
        assert_eq!(reply.status, 200);
    }
    .boxed()
}

/// A public entry takes the token from `x-kubeclaw-token`, or from the password of a `Proxy-Authorization: Basic`
/// (user ignored, token after the first colon); the header wins when both are present.
fn connect_public_credentials_and_precedence(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_tcp_echo().await;
        let (fx, id) = public_fixtures("connect_public_credentials_and_precedence", up.port());
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let authority = format!("{PUB_HOST}:{}", up.port());
        let basic = basic_proxy_auth("anything", &token);
        let variants: Vec<(&str, Vec<(&str, &str)>)> = vec![
            ("x-kubeclaw-token", vec![(TOKEN, &token)]),
            ("basic password", vec![("proxy-authorization", &basic)]),
            (
                "header wins over garbage basic",
                vec![(TOKEN, &token), ("proxy-authorization", "Basic !!")],
            ),
        ];
        for (what, headers) in variants {
            let mut reply = connect_via(handle.workload, &authority, &headers)
                .await
                .expect("connect");
            assert_eq!(reply.status, 200, "{what}");
            echo_roundtrip(&mut reply.stream).await;
        }
    }
    .boxed()
}

/// No credential on a public entry is a 407 with a Basic challenge; a malformed credential is a 407 too, never a 403;
/// an invalid token is 403; the remaining refusals keep their statuses and empty bodies.
fn connect_public_407_and_refusals(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_tcp_echo().await;
        let (mut fx, id) = public_fixtures("connect_public_407_and_refusals", up.port());
        let loop_id = format!("{id}-loop");
        fx.entries.push(public_entry(
            &loop_id,
            &["loop.pub.test"],
            &[up.port()],
            true,
        ));
        fx.resolver.set("loop.pub.test", &[local()]);
        let dead_id = format!("{id}-dead");
        let closed = closed_port();
        fx.entries
            .push(public_entry(&dead_id, &["dead.pub.test"], &[closed], true));
        fx.resolver.set("dead.pub.test", &[local()]);
        let token = fx.token("job-1", "user:alice", &[&id, &loop_id, &dead_id]);
        let tunnel_token = fx.tunnel_token("job-1", "user:alice", &[&id]);
        let resolver = fx.resolver.clone();
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let authority = format!("{PUB_HOST}:{}", up.port());
        for host in [PUB_HOST, "loop.pub.test"] {
            let control = format!("{host}:{}", up.port());
            let mut reply = connect_via(w, &control, &[(TOKEN, &token)])
                .await
                .expect("control connect");
            assert_eq!(reply.status, 200, "control {control}");
            echo_roundtrip(&mut reply.stream).await;
        }
        resolver.set("loop.pub.test", &[IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        let reply = connect_via(w, &authority, &[]).await.expect("connect");
        assert_eq!(reply.status, 407);
        let challenge = reply
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("proxy-authenticate"))
            .map(|(_, v)| v.as_str());
        assert_eq!(challenge, Some("Basic realm=\"kubeclaw\""));
        assert_empty_body(reply, "no credential").await;
        let empty_pw = basic_proxy_auth("user", "");
        let port = up.port();
        let checks: Vec<Check> = vec![
            (
                "malformed basic",
                authority.clone(),
                vec![("proxy-authorization", "Basic !!")],
                407,
            ),
            (
                "empty password",
                authority.clone(),
                vec![("proxy-authorization", &empty_pw)],
                407,
            ),
            (
                "invalid token",
                authority.clone(),
                vec![(TOKEN, "not-a-jwt")],
                403,
            ),
            (
                "tunnel token for a non-tunnel authority",
                authority.clone(),
                vec![(TOKEN, &tunnel_token)],
                404,
            ),
            (
                "host not admitted",
                format!("other.pub.test:{port}"),
                vec![(TOKEN, &token)],
                403,
            ),
            (
                "dns to loopback",
                format!("loop.pub.test:{port}"),
                vec![(TOKEN, &token)],
                403,
            ),
            (
                "closed port",
                format!("dead.pub.test:{closed}"),
                vec![(TOKEN, &token)],
                502,
            ),
        ];
        for (what, authority, headers, want) in checks {
            assert_eq!(
                status_of(w, &authority, &headers, what).await,
                want,
                "{what}"
            );
        }
        assert_eq!(
            up.hits(),
            2,
            "only the two control CONNECTs reached the upstream"
        );
    }
    .boxed()
}

/// A tcp entry admits a literal IP inside its cidr and ports; a literal outside it, or against a public-only entry, is
/// refused.
fn connect_tcp_literal_ip_cidr(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_tcp_echo().await;
        let mut fx = Fixtures::new();
        let id = format!("tcp-{}", slug("connect_tcp_literal_ip_cidr"));
        let ip = local_ip();
        let cidr = format!("{ip}/32");
        fx.entries
            .push(tcp_entry(&id, &[], &[cidr.as_str()], &[up.port()]));
        let pub_id = format!("pubonly-{}", slug("connect_tcp_literal_ip_cidr"));
        fx.entries
            .push(public_entry(&pub_id, &[PUB_HOST], &[up.port()], true));
        let token = fx.token("job-1", "user:alice", &[&id]);
        let pub_token = fx.token("job-1", "user:alice", &[&pub_id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let authority = format!("{ip}:{}", up.port());
        let mut reply = connect_via(w, &authority, &[(TOKEN, &token)])
            .await
            .expect("connect");
        assert_eq!(reply.status, 200);
        echo_roundtrip(&mut reply.stream).await;
        let outside = format!("198.51.100.7:{}", up.port());
        let got = status_of(w, &outside, &[(TOKEN, &token)], "literal outside the cidr").await;
        assert_eq!(got, 403);
        let got = status_of(
            w,
            &authority,
            &[(TOKEN, &pub_token)],
            "literal on a public entry",
        )
        .await;
        assert_eq!(got, 403);
        assert_eq!(up.hits(), 1);
    }
    .boxed()
}

/// Opens `n` CONNECTs, all expected 200; the streams are returned so they stay open.
pub(super) async fn open_n(
    w: SocketAddr,
    authority: &str,
    token: &str,
    n: usize,
) -> Vec<tokio::net::TcpStream> {
    let mut streams = Vec::new();
    for i in 0..n {
        let reply = connect_via(w, authority, &[(TOKEN, token)])
            .await
            .expect("connect");
        assert_eq!(reply.status, 200, "connection {i}");
        streams.push(reply.stream);
    }
    streams
}

/// Eight tunnels per entry, then a 503 until one closes; 32 public/tcp CONNECTs per principal on an entry, counted per
/// `<entry>\n<sub>`.
fn connect_caps_and_release(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        assert_eq!(TUNNEL_CAP, kubeclaw_broker::connect::MAX_TUNNELS_PER_ENTRY);
        assert_eq!(
            PUBLIC_CONNECT_CAP,
            kubeclaw_broker::connect::MAX_PUBLIC_CONNECTS_PER_PRINCIPAL
        );
        assert_eq!((TUNNEL_CAP, PUBLIC_CONNECT_CAP), (8, 32));
        let up = spawn_tcp_echo().await;
        let (mut fx, tun_id) = tunnel_fixtures("connect_caps_and_release", up.port());
        let tcp_id = format!("tcp-{}", slug("connect_caps_and_release"));
        let cidr = format!("{}/32", local_ip());
        fx.entries
            .push(tcp_entry(&tcp_id, &[], &[cidr.as_str()], &[up.port()]));
        let tun_token = fx.tunnel_token("job-1", "user:alice", &[&tun_id]);
        let tok_a = fx.token("job-1", "user:a", &[&tcp_id]);
        let tok_b = fx.token("job-1", "user:b", &[&tcp_id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let obs = handle.obs.clone();

        let tun_auth = format!("tun.test:{}", up.port());
        let mut tunnels = open_n(w, &tun_auth, &tun_token, TUNNEL_CAP).await;
        let ninth = connect_via(w, &tun_auth, &[(TOKEN, &tun_token)])
            .await
            .expect("connect");
        assert_eq!(ninth.status, 503);
        assert_empty_body(ninth, "ninth tunnel").await;
        let hit = wait_event_matching(obs.as_ref(), &tun_id, |e| e.reason == "cap_reached").await;
        assert!(
            hit.is_some(),
            "no cap_reached event: {:?}",
            obs.events(&tun_id)
        );
        tunnels.pop();
        let mut released = false;
        let deadline = tokio::time::Instant::now() + WAIT;
        while tokio::time::Instant::now() < deadline {
            let r = connect_via(w, &tun_auth, &[(TOKEN, &tun_token)])
                .await
                .expect("connect");
            if r.status == 200 {
                tunnels.push(r.stream);
                released = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(released, "a closed tunnel did not release its slot");
        drop(tunnels);

        let tcp_auth = format!("{}:{}", local_ip(), up.port());
        let mut mine = open_n(w, &tcp_auth, &tok_a, PUBLIC_CONNECT_CAP).await;
        let over = connect_via(w, &tcp_auth, &[(TOKEN, &tok_a)])
            .await
            .expect("connect");
        assert_eq!(over.status, 503);
        assert_empty_body(over, "33rd public/tcp connect").await;
        let hit = wait_event_matching(obs.as_ref(), &tcp_id, |e| e.reason == "cap_reached").await;
        assert!(
            hit.is_some(),
            "no cap_reached event: {:?}",
            obs.events(&tcp_id)
        );
        let other = connect_via(w, &tcp_auth, &[(TOKEN, &tok_b)])
            .await
            .expect("connect");
        assert_eq!(other.status, 200, "another principal shares the cap");
        mine.push(other.stream);
        drop(mine);
    }
    .boxed()
}

/// With a 1 s idle timeout an idle pipe is closed (EOF within `WAIT`), tunnel and public/tcp alike; a pipe that moves a
/// byte every 250 ms stays open past the timeout (idle resets, there is no maximum lifetime).
fn connect_idle_timeout_closes_both_kinds(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        assert_eq!((IDLE_SECS, PUBLIC_CONNECT_DIAL_SECS), (300, 10));
        let up = spawn_tcp_echo().await;
        let (mut fx, tun_id) = tunnel_fixtures("connect_idle_timeout_closes_both_kinds", up.port());
        let tcp_id = format!("tcp-{}", slug("connect_idle_timeout_closes_both_kinds"));
        let cidr = format!("{}/32", local_ip());
        fx.entries
            .push(tcp_entry(&tcp_id, &[], &[cidr.as_str()], &[up.port()]));
        fx.idle_timeout = Duration::from_secs(1);
        let tun_token = fx.tunnel_token("job-1", "user:alice", &[&tun_id]);
        let tcp_token = fx.token("job-1", "user:alice", &[&tcp_id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let tun_auth = format!("tun.test:{}", up.port());
        let tcp_auth = format!("{}:{}", local_ip(), up.port());
        for (what, authority, token) in [
            ("tunnel", &tun_auth, &tun_token),
            ("public/tcp", &tcp_auth, &tcp_token),
        ] {
            let mut idle = connect_via(w, authority, &[(TOKEN, token)])
                .await
                .expect("connect");
            assert_eq!(idle.status, 200, "{what}");
            let mut buf = [0u8; 1];
            let n = tokio::time::timeout(WAIT, idle.stream.read(&mut buf))
                .await
                .unwrap_or_else(|_| panic!("{what}: idle stream not closed within WAIT"));
            assert!(matches!(n, Ok(0) | Err(_)), "{what}: read {n:?}");
            let mut busy = connect_via(w, authority, &[(TOKEN, token)])
                .await
                .expect("connect");
            assert_eq!(busy.status, 200, "{what}");
            let start = tokio::time::Instant::now();
            while start.elapsed() < Duration::from_secs(3) {
                echo_roundtrip(&mut busy.stream).await;
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            echo_roundtrip(&mut busy.stream).await;
        }
    }
    .boxed()
}

/// How long a dial hangs before it is refused: past the 2 s access-log flush of the Envoy plane, so the flush fires
/// while the dial is unfinished (it must not take it for an established tunnel; the Envoy cases assert the entry was
/// seen), and still 0.5 s short of the 3 s SYN retransmit.
pub(super) const SLOW_DIAL: Duration = Duration::from_millis(2500);

/// On the Envoy plane (the Rust plane records no access-log wire), the decision service must have received at least one
/// periodic entry without a response code for the request whose authority contains `needle` (the dial's host:port;
/// the path is rewritten upstream). The defect these cases guard is taking such an entry for an established tunnel,
/// which is untested if none arrived.
pub(super) async fn assert_pending_periodic_seen(obs: &dyn Observe, needle: &str) {
    if obs.data_plane_stats().is_none() {
        return;
    }
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let wire = obs.wire_entries();
        if kubeclaw_broker::envoy::testkit::pending_periodic_count(&wire, needle) > 0 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no pre-establishment periodic access-log entry (no response code) was seen for '{needle}' before the dial \
             was refused; the slow-dial case did not exercise the unfinished-dial path ({} entries recorded)",
            wire.len()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A tunnel whose dial hangs for more than the flush interval and then fails is one `denied dial_failed` audit line,
/// one event and one `upstream_error` request: never an `allowed` line or an `ok` request.
fn connect_slow_dial_failure_is_dial_failed(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let mut hole = Blackhole::new().await;
        let (mut fx, id) = tunnel_fixtures("connect_slow_dial_failure_is_dial_failed", hole.port());
        let echo = spawn_tcp_echo().await;
        let ok_id = format!("{id}-ok");
        fx.entries
            .push(tunnel_entry(&ok_id, "ok.test", echo.port()));
        fx.resolver.set("ok.test", &[local()]);
        let token = fx.tunnel_token("job-1", "user:alice", &[&id]);
        let ok_token = fx.tunnel_token("job-1", "user:alice", &[&ok_id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let (w, obs) = (handle.workload, handle.obs.clone());
        // Control: the same shape of request, to a reachable echo, is a 200.
        let control = connect_via(
            w,
            &format!("ok.test:{}", echo.port()),
            &[(TOKEN, &ok_token)],
        )
        .await
        .expect("control connect");
        assert_eq!(control.status, 200, "control");
        let started = std::time::Instant::now();
        let hole_port = hole.port();
        let auth = format!("tun.test:{hole_port}");
        let client = tokio::spawn(async move { connect_via(w, &auth, &[(TOKEN, &token)]).await });
        tokio::time::sleep(SLOW_DIAL).await;
        hole.release();
        let reply = client.await.expect("join").expect("connect answered");
        assert!(
            started.elapsed() >= Duration::from_secs(2),
            "the dial was not slow"
        );
        assert_eq!(reply.status, 502, "slow dial refused");
        assert_pending_periodic_seen(obs.as_ref(), &format!(":{hole_port}")).await;
        let line = wait_audit(obs.as_ref(), &id, "decision=denied reason=dial_failed").await;
        assert!(line.is_some(), "{:?}", obs.audit_lines(&id));
        let lines = obs.audit_lines(&id);
        assert!(
            !lines.iter().any(|l| l.contains("decision=allowed")),
            "an unfinished dial was audited as established: {lines:?}"
        );
        let event = wait_event_matching(obs.as_ref(), &id, |e| e.reason == "dial_failed").await;
        assert!(event.is_some(), "{:?}", obs.events(&id));
        let series = |outcome: &str| {
            let s =
                format!("kubeclaw_broker_requests_total{{entry=\"{id}\",outcome=\"{outcome}\"}}");
            super::observe::metric(&obs.metrics(), &s)
        };
        assert_eq!(series("upstream_error"), 1.0, "{}", obs.metrics());
        assert_eq!(series("ok"), 0.0, "counted as established");
    }
    .boxed()
}
