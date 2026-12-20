//! Envoy-only cap, restart and overload cases (spec 5.6, 5.8, 6.4): the concurrency caps are rebuilt from the access
//! log, so what survives a decision-service restart, an Envoy death and a silent connection is only observable on the
//! Envoy plane. Each case starts exactly one plane instance (`restart_decision` acts on the most recent live start).

use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::FutureExt;

use super::connect::{assert_empty_body, open_n as open_tunnels, tunnel_fixtures};
use super::websocket::{open_n as open_pipes, refused, ws_fixtures};
use crate::client::{connect_via, send, RawReq};
use crate::contract::{PUBLIC_CONNECT_CAP, TUNNEL_CAP, WS_CAP};
use crate::fixtures::{host_entry, local_ip, slug, tcp_entry, Fixtures};
use crate::plane::{DataPlane, DataPlaneSignal, Observe, WAIT};
use crate::runner::{Area, Case, Scope};
use crate::upstream::{spawn_http, spawn_tcp_echo, spawn_ws_echo, Reply};

macro_rules! case {
    ($name:ident) => {
        Case {
            name: stringify!($name),
            area: Area::Envoy,
            scope: Scope::Only(&["envoy"]),
            run: |p| $name(p).boxed(),
        }
    };
}

pub fn cases() -> Vec<Case> {
    let mut v = vec![
        case!(caps_rebuild_after_decision_restart),
        case!(caps_release_on_close_and_on_envoy_death),
        case!(overload_sheds_with_503_overloaded),
        case!(public_connect_cap_32_per_principal),
        case!(decision_down_is_an_empty_503),
    ];
    if kubeclaw_broker::envoy::testkit::WS_REFRESH {
        v.push(case!(ws_cap_refresh_and_expiry));
    }
    v
}

const TOKEN: &str = "x-kubeclaw-token";

/// The slot book's expiry: three 2 s access-log flushes.
const SLOT_TTL: Duration = Duration::from_secs(6);

/// Polls `f` every 25 ms until it holds or `within` passes; returns how long it took.
async fn until(within: Duration, mut f: impl FnMut() -> bool) -> Option<Duration> {
    let start = tokio::time::Instant::now();
    loop {
        if f() {
            return Some(start.elapsed());
        }
        if start.elapsed() >= within {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn permits(obs: &dyn Observe) -> usize {
    obs.open_permits()
        .expect("the plane reports its open permits")
}

/// Eight tunnels, a 503 for the ninth. The decision service restarts (a new slot book, the permits of the old one
/// dropped): within 4 s the access log's refreshes rebuild the eight and the ninth is refused again. Whether a ninth
/// tunnel opens between the restart and the rebuild is not asserted (spec 5.8: fail-open window, documented).
fn caps_rebuild_after_decision_restart(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_tcp_echo().await;
        let (fx, id) = tunnel_fixtures("caps_rebuild_after_decision_restart", up.port());
        let token = fx.tunnel_token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let (w, obs) = (handle.workload, handle.obs.clone());
        let auth = format!("tun.test:{}", up.port());
        let tunnels = open_tunnels(w, &auth, &token, TUNNEL_CAP).await;
        let ninth = connect_via(w, &auth, &[(TOKEN, &token)])
            .await
            .expect("connect");
        assert_eq!(ninth.status, 503, "the ninth tunnel before the restart");
        assert_eq!(permits(obs.as_ref()), TUNNEL_CAP);

        plane.restart_decision().await.expect("restart");
        println!(
            "caps_rebuild_after_decision_restart: {} held right after the restart (the fail-open window; not asserted)",
            permits(obs.as_ref())
        );
        let rebuilt = until(Duration::from_secs(4), || {
            permits(obs.as_ref()) == TUNNEL_CAP
        })
        .await;
        assert!(
            rebuilt.is_some(),
            "the book did not re-adopt the {TUNNEL_CAP} open tunnels within 4 s: {} held",
            permits(obs.as_ref())
        );
        println!("caps_rebuild_after_decision_restart: rebuilt in {rebuilt:?}");
        let ninth = connect_via(w, &auth, &[(TOKEN, &token)])
            .await
            .expect("connect");
        assert_eq!(ninth.status, 503, "the ninth tunnel after the rebuild");
        assert_empty_body(ninth, "ninth tunnel after the rebuild").await;
        assert_eq!(permits(obs.as_ref()), TUNNEL_CAP, "no extra slot adopted");
        drop(tunnels);
        let freed = until(WAIT, || permits(obs.as_ref()) == 0).await;
        assert!(
            freed.is_some(),
            "closed tunnels did not release their adopted slots"
        );
    }
    .boxed()
}

/// A closed tunnel frees its slot and the next opens; when Envoy dies the access-log stream breaks and every slot bound
/// to it is released within a second.
fn caps_release_on_close_and_on_envoy_death(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_tcp_echo().await;
        let (fx, id) = tunnel_fixtures("caps_release_on_close_and_on_envoy_death", up.port());
        let token = fx.tunnel_token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let (w, obs) = (handle.workload, handle.obs.clone());
        let auth = format!("tun.test:{}", up.port());
        let mut tunnels = open_tunnels(w, &auth, &token, TUNNEL_CAP).await;
        assert_eq!(permits(obs.as_ref()), TUNNEL_CAP);
        tunnels.pop();
        let freed = until(WAIT, || permits(obs.as_ref()) == TUNNEL_CAP - 1).await;
        assert!(freed.is_some(), "a closed tunnel did not release its slot");
        let next = connect_via(w, &auth, &[(TOKEN, &token)])
            .await
            .expect("connect");
        assert_eq!(next.status, 200, "the freed slot is usable");
        tunnels.push(next.stream);
        assert_eq!(permits(obs.as_ref()), TUNNEL_CAP);

        assert!(obs.signal_data_plane(DataPlaneSignal::Kill), "kill Envoy");
        let released = until(Duration::from_secs(1), || permits(obs.as_ref()) == 0).await;
        assert!(
            released.is_some(),
            "{} slots still held 1 s after Envoy died",
            permits(obs.as_ref())
        );
        println!("caps_release_on_close_and_on_envoy_death: released in {released:?}");
        drop(tunnels);
    }
    .boxed()
}

/// Open WebSocket pipes keep their slots past the 6 s expiry because the access log refreshes them every 2 s (12 s
/// here, a ninth is still refused). A slot whose connection goes silent (Envoy frozen: no refresh, no stream error)
/// expires within 7 s of its last refresh (checked within 8 s of the freeze).
fn ws_cap_refresh_and_expiry(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        assert_eq!(WS_CAP, 8);
        let up = spawn_ws_echo(None).await;
        let (fx, id) = ws_fixtures("ws_cap_refresh_and_expiry", &up);
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let (w, obs) = (handle.workload, handle.obs.clone());
        let pipes = open_pipes(w, &id, &token, WS_CAP).await;
        assert_eq!(permits(obs.as_ref()), WS_CAP);
        tokio::time::sleep(2 * SLOT_TTL).await;
        assert_eq!(
            permits(obs.as_ref()),
            WS_CAP,
            "an open pipe lost its slot to expiry"
        );
        let r = refused(w, &format!("/{id}/chat"), &[(TOKEN, &token)], "ninth pipe").await;
        assert_eq!(r.status, 503, "{}", r.text());

        assert!(obs.signal_data_plane(DataPlaneSignal::Freeze), "freeze");
        // Worst case 6 s expiry + 1 s expiry tick = 7 s after the last refresh; 1 s more for the freeze itself.
        let expired = until(Duration::from_secs(8), || permits(obs.as_ref()) == 0).await;
        obs.signal_data_plane(DataPlaneSignal::Thaw);
        assert!(
            expired.is_some(),
            "{} slots still held 8 s after the access log went silent",
            permits(obs.as_ref())
        );
        println!("ws_cap_refresh_and_expiry: expired in {expired:?}");
        drop(pipes);
    }
    .boxed()
}

/// A 1-byte heap budget (`EnvoyPlane::with_heap(1)`): Envoy's overload manager is at 100% of its heap budget from the start and
/// stops accepting requests: a request on the workload port is 503 with the body `overloaded`.
fn overload_sheds_with_503_overloaded(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "overload_sheds_with_503_overloaded";
        let fx = Fixtures::new();
        let handle = plane.start_with_heap(fx, 1).await.expect("plane starts");
        // The overload manager refreshes every 250 ms, so the action is not yet active in the first moments after
        // readiness: probe until the first shed (bounded), then every answer must be the shed answer.
        let target = format!("/{}/x", slug(name));
        let mut r = send(handle.workload, RawReq::get(&target))
            .await
            .expect("response");
        let deadline = tokio::time::Instant::now() + WAIT;
        while r.status != 503 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
            r = send(handle.workload, RawReq::get(&target))
                .await
                .expect("response");
        }
        assert_eq!(r.status, 503, "{}", r.text());
        assert_eq!(r.text(), "overloaded");
        // Proof that the overload manager shed it, not some other 503 (the stats port is shed too, so read the admin).
        let stats = handle
            .obs
            .data_plane_stats()
            .expect("the data plane's stats");
        assert_eq!(
            stat(
                &stats,
                "overload.envoy.overload_actions.stop_accepting_requests.active"
            ),
            1,
            "the stop_accepting_requests action is not active"
        );
        assert!(
            stat(&stats, "http.http.downstream_rq_overload_close") >= 1,
            "no request was counted as shed by the overload manager"
        );
        for _ in 0..3 {
            let again = send(handle.workload, RawReq::get(&target))
                .await
                .expect("response");
            assert_eq!((again.status, again.text().as_str()), (503, "overloaded"));
        }
    }
    .boxed()
}

/// 32 public/tcp CONNECTs per principal on an entry: the 33rd is a 503, another principal still opens, and a closed
/// connection releases its slot.
fn public_connect_cap_32_per_principal(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "public_connect_cap_32_per_principal";
        assert_eq!(PUBLIC_CONNECT_CAP, 32);
        let up = spawn_tcp_echo().await;
        let mut fx = Fixtures::new();
        let id = format!("tcp-{}", slug(name));
        let cidr = format!("{}/32", local_ip());
        fx.entries
            .push(tcp_entry(&id, &[], &[cidr.as_str()], &[up.port()]));
        let tok_a = fx.token("job-1", "user:a", &[&id]);
        let tok_b = fx.token("job-1", "user:b", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let (w, obs) = (handle.workload, handle.obs.clone());
        let auth = format!("{}:{}", local_ip(), up.port());
        let mut mine = open_tunnels(w, &auth, &tok_a, PUBLIC_CONNECT_CAP).await;
        assert_eq!(permits(obs.as_ref()), PUBLIC_CONNECT_CAP);
        let over = connect_via(w, &auth, &[(TOKEN, &tok_a)])
            .await
            .expect("connect");
        assert_eq!(over.status, 503, "the 33rd connect");
        assert_empty_body(over, "33rd public/tcp connect").await;
        let other = connect_via(w, &auth, &[(TOKEN, &tok_b)])
            .await
            .expect("connect");
        assert_eq!(other.status, 200, "another principal has its own count");
        mine.pop();
        let freed = until(WAIT, || permits(obs.as_ref()) == PUBLIC_CONNECT_CAP).await;
        assert!(freed.is_some(), "a closed connect did not release its slot");
        let again = connect_via(w, &auth, &[(TOKEN, &tok_a)])
            .await
            .expect("connect");
        assert_eq!(again.status, 200, "the released slot is usable");
        drop((mine, other, again));
    }
    .boxed()
}

/// With the decision service down ext_authz fails (`status_on_error` 503) and the answer is an empty 503: not the
/// overload answer, and the upstream sees nothing.
fn decision_down_is_an_empty_503(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let up = spawn_http(Reply::Ok).await;
        let mut fx = Fixtures::new();
        let id = format!("up-{}", slug("decision_down_is_an_empty_503"));
        fx.secrets.put_file("up-secret", "token", "s3cret-down");
        fx.entries.push(host_entry(
            &id,
            &up,
            Some("up-secret"),
            kubeclaw_broker::CredentialPosition::Header,
        ));
        let token = fx.token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let target = format!("/{id}/x");
        let r = send(handle.workload, RawReq::get(&target).token(&token))
            .await
            .expect("response");
        assert_eq!(r.status, 200, "positive control: {}", r.text());
        plane
            .stop_decision()
            .await
            .expect("stop the decision service");
        let r = send(handle.workload, RawReq::get(&target).token(&token))
            .await
            .expect("response");
        assert_eq!(r.status, 503, "{}", r.text());
        assert_eq!(r.text(), "", "the decision-down answer has no body");
        assert_eq!(
            up.hits(),
            1,
            "a request reached the upstream without a decision"
        );
    }
    .boxed()
}

/// One `name: value` stat of Envoy's admin text (0 when absent).
fn stat(text: &str, name: &str) -> u64 {
    text.lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(": "))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}
