//! What the plane reports: audit lines, egress events, metrics, and the absence of every secret from all of them.

use std::net::{IpAddr, SocketAddr};

use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use kubeclaw_broker::{CatalogEntry, CredentialPosition, Destination, ServicePosition};
use uuid::Uuid;

use crate::client::{connect_via, send, ws_handshake, RawReq, RawResp};
use crate::contract::TUNNEL_CAP;
use crate::fixtures::{
    descriptor, dynamic_policy, host_entry, local_ip, managed_locator, public_entry, slug,
    tcp_entry, tunnel_entry, ws_entry, Fixtures, Pki,
};
use crate::plane::{
    wait_audit, wait_event_matching, wait_events, DataPlane, EgressEvent, Observe, PlaneHandle,
    WAIT,
};
use crate::runner::{Area, Case, Scope};
use crate::upstream::Upstream;
use crate::upstream::{closed_port, spawn_http, spawn_tcp_echo, spawn_tls, spawn_ws_echo, Reply};

macro_rules! case {
    ($name:ident) => {
        Case {
            name: stringify!($name),
            area: Area::Observability,
            scope: Scope::All,
            run: |p| $name(p).boxed(),
        }
    };
}

pub fn cases() -> Vec<Case> {
    vec![
        case!(audit_one_line_per_path_request),
        case!(audit_public_and_dynamic_line_formats),
        case!(audit_tunnel_connect_ws_lines),
        case!(events_only_for_denied_and_failed),
        case!(metrics_families_and_outcomes),
        case!(no_stamped_credential_in_any_log_line),
        case!(entry_ids_isolate_parallel_cases),
        case!(observe_today_public_dns_denied_not_counted),
    ]
}

const TOKEN: &str = "x-kubeclaw-token";
const PUB_HOST: &str = "api.pub.test";

/// The closed set of `reason=` words an audit line may carry.
const REASONS: [&str; 13] = [
    "not_admitted",
    "invalid_token",
    "no_credential",
    "deny_list",
    "dns_failed",
    "cap_reached",
    "dial_failed",
    "upstream_error",
    "tls_failed",
    "not_ipv4",
    "unsupported_position",
    "out_of_scope",
    "path_not_allowed",
];

/// The value of the sample whose line is `series` followed by a space and a number; 0.0 when absent. The families are
/// process-global, so callers assert deltas.
pub fn metric(text: &str, series: &str) -> f64 {
    text.lines()
        .find_map(|l| {
            let rest = l.strip_prefix(series)?;
            rest.strip_prefix(' ')?.trim().parse().ok()
        })
        .unwrap_or(0.0)
}

fn local() -> IpAddr {
    IpAddr::V4(local_ip())
}

fn entry_id(case: &str) -> String {
    format!("up-{}", slug(case))
}

fn dest_of(up: &Upstream) -> String {
    format!("{}:{}", local_ip(), up.port())
}

/// One `Host` entry stamping `secret`, its upstream and a token naming it.
async fn one(id: &str, reply: Reply, secret: &str) -> (Upstream, Fixtures, String) {
    let up = spawn_http(reply).await;
    let mut fx = Fixtures::new();
    fx.secrets.put_file("up-secret", "token", secret);
    fx.entries.push(host_entry(
        id,
        &up,
        Some("up-secret"),
        CredentialPosition::Header,
    ));
    let token = fx.token("job-1", "user:alice", &[id]);
    (up, fx, token)
}

async fn get(w: SocketAddr, target: &str, token: Option<&str>) -> RawResp {
    let mut req = RawReq::get(target);
    if let Some(t) = token {
        req = req.token(t);
    }
    send(w, req).await.expect("response")
}

fn assert_status(r: &RawResp, status: u16, what: &str) {
    assert_eq!(r.status, status, "{what}: {}", r.text());
}

/// Every `reason=` word of the lines is from the closed set (or `-`).
fn assert_reasons_closed(lines: &[String]) {
    for l in lines {
        let Some((_, rest)) = l.split_once(" reason=") else {
            continue;
        };
        let word = rest.split_whitespace().next().unwrap_or("");
        assert!(
            word == "-" || REASONS.contains(&word),
            "reason {word:?} outside the closed set in {l}"
        );
    }
}

/// An allowed request writes exactly one audit line; each refusal writes one more with the closed-set reason, and no
/// line carries a token, the secret, the path or the query.
fn audit_one_line_per_path_request(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let id = entry_id("audit_one_line_per_path_request");
        let secret = "s3cret-aud1";
        let (up, mut fx, token) = one(&id, Reply::Ok, secret).await;
        let other = format!("{id}-other");
        fx.entries.push(host_entry(
            &other,
            &up,
            Some("up-secret"),
            CredentialPosition::Header,
        ));
        let elsewhere = fx.token("job-1", "user:alice", &[&other]);
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let target = format!("/{id}/private-path?q=zzz-query");
        let allowed = get(w, &target, Some(&token)).await;
        assert_status(&allowed, 200, "allowed");
        assert_status(&get(w, &target, Some("garbage")).await, 401, "garbage");
        assert_status(&get(w, &target, None).await, 401, "no token");
        assert_status(&get(w, &target, Some(&elsewhere)).await, 403, "other");
        wait_audit(handle.obs.as_ref(), &id, "reason=not_admitted")
            .await
            .expect("the not_admitted line");
        let lines = handle.obs.audit_lines(&id);
        assert_eq!(lines.len(), 4, "one line per request: {lines:#?}");
        let head = "kubeclaw-broker: audit principal=";
        let dest = dest_of(&up);
        assert_eq!(
            lines[0],
            format!(
                "{head}user:alice workload=job-1 entry={id} dest={dest} decision=allowed reason=-"
            )
        );
        let denied = [
            (1, "anonymous workload=-", "invalid_token"),
            (2, "anonymous workload=-", "no_credential"),
            (3, "user:alice workload=job-1", "not_admitted"),
        ];
        for (i, who, reason) in denied {
            let want =
                format!("{head}{who} entry={id} dest={dest} decision=denied reason={reason}");
            assert_eq!(lines[i], want, "line {i}");
        }
        assert_reasons_closed(&lines);
        for l in &lines {
            for leak in [&token, &elsewhere, secret, "private-path", "zzz-query"] {
                assert!(!l.contains(leak), "{leak} leaked into {l}");
            }
        }
    }
    .boxed()
}

/// A public entry (TLS upstream for `api.pub.test`) and a dynamic service on the same upstream.
struct Rig {
    up: Upstream,
    fx: Fixtures,
    pub_id: String,
    pub_token: String,
    owner: Uuid,
    svc: Uuid,
    svc_token: String,
}

async fn rig(case: &str, secret: &str) -> Rig {
    let pki = Pki::new(&[PUB_HOST, "api.acme.test"], &[]);
    let up = spawn_tls(Reply::Ok, &pki).await;
    let mut fx = Fixtures::new();
    fx.ca_pem = Some(pki.ca_pem.clone());
    for h in [PUB_HOST, "api.acme.test"] {
        fx.resolver.set(h, &[local()]);
    }
    let pub_id = format!("pub-{}", slug(case));
    fx.entries
        .push(public_entry(&pub_id, &[PUB_HOST], &[up.port()], true));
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
        .put_managed(managed_locator(owner, svc), secret, binding);
    let pub_token = fx.token("job-1", "user:alice", &[&pub_id]);
    let svc_token = fx.user_token(owner, std::slice::from_ref(&desc), "turn-1");
    Rig {
        up,
        fx,
        pub_id,
        pub_token,
        owner,
        svc,
        svc_token,
    }
}

/// The public and dynamic audit lines carry their kind fields, and every reason is from the closed set.
fn audit_public_and_dynamic_line_formats(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let r = rig("audit_public_and_dynamic_line_formats", "s3cret-aud2").await;
        let handle = plane.start(r.fx).await.expect("plane starts");
        let w = handle.workload;
        let port = r.up.port();
        let allowed = format!("/{}/{PUB_HOST}:{port}/v1/p", r.pub_id);
        assert_status(&get(w, &allowed, Some(&r.pub_token)).await, 200, "public");
        let denied = format!("/{}/other.pub.test:{port}/v1/p", r.pub_id);
        assert_status(&get(w, &denied, Some(&r.pub_token)).await, 403, "denied");
        let dynamic = format!("/s/{}/v1/p", r.svc);
        assert_status(&get(w, &dynamic, Some(&r.svc_token)).await, 200, "dynamic");
        let svc_entry = format!("svc:{}", r.svc);
        wait_audit(handle.obs.as_ref(), &svc_entry, "decision=allowed")
            .await
            .expect("the dynamic line");
        let pub_lines = handle.obs.audit_lines(&r.pub_id);
        assert_eq!(pub_lines.len(), 2, "{pub_lines:#?}");
        let head = "kubeclaw-broker: audit principal=user:alice workload=job-1";
        assert_eq!(
            pub_lines[0],
            format!(
                "{head} entry={} kind=public host={PUB_HOST} port={port} decision=allowed status=200 reason=-",
                r.pub_id
            )
        );
        assert_eq!(
            pub_lines[1],
            format!(
                "{head} entry={} kind=public host=other.pub.test port={port} decision=denied status=- reason=not_admitted",
                r.pub_id
            )
        );
        let dyn_lines = handle.obs.audit_lines(&svc_entry);
        assert_eq!(dyn_lines.len(), 1, "{dyn_lines:#?}");
        assert!(
            dyn_lines[0].starts_with("kubeclaw-broker: audit principal="),
            "{}",
            dyn_lines[0]
        );
        let owner_part = format!("entry={svc_entry} owner={}", r.owner);
        assert!(dyn_lines[0].contains(&owner_part), "{}", dyn_lines[0]);
        let mut all = pub_lines;
        all.extend(dyn_lines);
        assert_reasons_closed(&all);
    }
    .boxed()
}

fn has_line(lines: &[String], parts: &[&str]) -> bool {
    lines.iter().any(|l| parts.iter().all(|p| l.contains(p)))
}

fn assert_line(lines: &[String], parts: &[&str], what: &str) {
    assert!(has_line(lines, parts), "{what}: {parts:?} in {lines:#?}");
}

/// The close line of a pipe carries the byte counts and the duration.
fn assert_close(lines: &[String], kind: &str) {
    assert_line(
        lines,
        &[
            "event=close",
            kind,
            "bytes_sent=",
            "bytes_received=",
            "duration_ms=",
        ],
        "close line",
    );
}

async fn echo_once(stream: &mut tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream.write_all(b"hello").await.expect("write");
    let mut buf = [0u8; 5];
    tokio::time::timeout(WAIT, stream.read_exact(&mut buf))
        .await
        .expect("echo within WAIT")
        .expect("echo read");
}

/// Tunnel, public, tcp and WebSocket pipes each write open (allowed and denied) and close lines.
fn audit_tunnel_connect_ws_lines(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let case = "audit_tunnel_connect_ws_lines";
        let echo = spawn_tcp_echo().await;
        let wsup = spawn_ws_echo(None).await;
        let mut fx = Fixtures::new();
        let (tun, publ, tcp, ws) = (
            format!("tun-{}", slug(case)),
            format!("pub-{}", slug(case)),
            format!("tcp-{}", slug(case)),
            format!("ws-{}", slug(case)),
        );
        let cidr = format!("{}/32", local_ip());
        fx.entries.push(tunnel_entry(&tun, "tun.test", echo.port()));
        fx.entries
            .push(public_entry(&publ, &[PUB_HOST], &[echo.port()], true));
        fx.entries
            .push(tcp_entry(&tcp, &[], &[cidr.as_str()], &[echo.port()]));
        fx.secrets.put_file("up-secret", "token", "s3cret-aud3");
        fx.entries.push(ws_entry(&ws, &wsup, Some("up-secret")));
        for h in ["tun.test", PUB_HOST] {
            fx.resolver.set(h, &[local()]);
        }
        fx.resolver.set(&local_ip().to_string(), &[local()]);
        let tun_tok = fx.tunnel_token("job-1", "user:alice", &[&tun]);
        let tok = fx.token("job-1", "user:alice", &[&publ, &tcp, &ws]);
        let handle = plane.start(fx).await.expect("plane starts");
        let (w, obs) = (handle.workload, handle.obs.clone());
        let tun_auth = format!("tun.test:{}", echo.port());
        let mut r = connect_via(w, &tun_auth, &[(TOKEN, &tun_tok)])
            .await
            .expect("tunnel connect");
        assert_eq!(r.status, 200);
        echo_once(&mut r.stream).await;
        drop(r);
        let r = connect_via(w, &tun_auth, &[]).await.expect("tunnel denied");
        assert_eq!(r.status, 401);
        let pub_auth = format!("{PUB_HOST}:{}", echo.port());
        let mut r = connect_via(w, &pub_auth, &[(TOKEN, &tok)])
            .await
            .expect("public connect");
        assert_eq!(r.status, 200);
        echo_once(&mut r.stream).await;
        drop(r);
        let tcp_auth = format!("{}:{}", local_ip(), echo.port());
        let mut r = connect_via(w, &tcp_auth, &[(TOKEN, &tok)])
            .await
            .expect("tcp connect");
        assert_eq!(r.status, 200);
        echo_once(&mut r.stream).await;
        drop(r);
        let (resp, stream) = ws_handshake(w, &format!("/{ws}/chat"), &[(TOKEN, &tok)])
            .await
            .expect("ws");
        assert_eq!(resp.status, 101);
        drop(stream);
        let (resp, _) = ws_handshake(w, &format!("/{ws}/chat"), &[])
            .await
            .expect("ws denied");
        assert_eq!(resp.status, 401);
        for id in [&tun, &publ, &tcp, &ws] {
            wait_audit(obs.as_ref(), id, "event=close")
                .await
                .unwrap_or_else(|| panic!("no close line for {id}"));
        }
        let (t, p, c, s) = (
            obs.audit_lines(&tun),
            obs.audit_lines(&publ),
            obs.audit_lines(&tcp),
            obs.audit_lines(&ws),
        );
        assert_line(
            &t,
            &["tunnel_audit event=connect", "decision=allowed"],
            "tunnel",
        );
        assert_line(
            &t,
            &["tunnel_audit event=connect", "decision=denied"],
            "tunnel",
        );
        assert_close(&t, "tunnel_audit");
        assert_line(
            &p,
            &[
                "kind=public",
                &format!("host={PUB_HOST}"),
                "decision=allowed",
            ],
            "public",
        );
        assert_close(&p, "kind=public");
        assert_line(
            &c,
            &[
                "kind=tcp",
                &format!("host={}", local_ip()),
                "decision=allowed",
            ],
            "tcp",
        );
        assert_close(&c, "kind=tcp");
        assert_line(&s, &["tunnel_audit event=ws", "decision=allowed"], "ws");
        assert_line(&s, &["tunnel_audit event=ws", "decision=denied"], "ws");
        assert_close(&s, "tunnel_audit");
        let mut all = t;
        all.extend(p);
        all.extend(c);
        all.extend(s);
        assert_reasons_closed(&all);
    }
    .boxed()
}

fn set_host(e: &mut CatalogEntry, host: &str, port: u16) {
    e.destination = Destination::Host {
        host: host.to_string(),
        port,
    };
}

/// The event shape: `host:port` only, short, attributed.
fn assert_event_shape(e: &EgressEvent, entry: &str) {
    assert_eq!(e.entry, entry);
    assert!(e.dest.len() <= 255, "{e:?}");
    assert!(
        !e.dest.contains('/') && !e.dest.contains('?'),
        "path or query in dest: {e:?}"
    );
    assert!(e.dest.contains(':'), "dest is not host:port: {e:?}");
    assert!(e.count >= 1, "{e:?}");
}

async fn expect_event(obs: &dyn Observe, entry: &str, reason: &str) -> EgressEvent {
    let hit = wait_event_matching(obs, entry, |e| e.reason == reason).await;
    let e = hit.unwrap_or_else(|| panic!("no {reason} event for {entry}: {:?}", obs.events(entry)));
    assert_event_shape(&e, entry);
    e
}

/// Entries, upstreams and tokens of `events_only_for_denied_and_failed`.
struct Events {
    fx: Fixtures,
    up: Upstream,
    redirect: Upstream,
    echo: Upstream,
    tls: Upstream,
    ids: [String; 6],
    token: String,
    elsewhere: String,
    tun_token: String,
    pub_token: String,
}

async fn events_rig(case: &str) -> Events {
    let secret = "s3cret-evt";
    let id = |p: &str| format!("{p}-{}", slug(case));
    let ids = [
        id("up"),
        id("loop"),
        id("dead"),
        id("redir"),
        id("tun"),
        id("pub"),
    ];
    let (up, mut fx, _) = one(&ids[0], Reply::Ok, secret).await;
    let redirect = spawn_http(Reply::Redirect("https://elsewhere.test/x")).await;
    let echo = spawn_tcp_echo().await;
    let pki = Pki::new(&[PUB_HOST], &[]);
    let tls = spawn_tls(Reply::Ok, &pki).await;
    fx.ca_pem = Some(pki.ca_pem.clone());
    let mut looped = host_entry(&ids[1], &up, Some("up-secret"), CredentialPosition::Header);
    set_host(&mut looped, "localhost", up.port());
    fx.resolver
        .set("localhost", &[IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)]);
    let mut dead = host_entry(&ids[2], &up, Some("up-secret"), CredentialPosition::Header);
    set_host(&mut dead, &local_ip().to_string(), closed_port());
    let redir = host_entry(
        &ids[3],
        &redirect,
        Some("up-secret"),
        CredentialPosition::Header,
    );
    fx.entries.extend([looped, dead, redir]);
    fx.entries
        .push(tunnel_entry(&ids[4], "tun.test", echo.port()));
    fx.entries.push(public_entry(
        &ids[5],
        &[PUB_HOST, "wrong.pub.test"],
        &[tls.port()],
        true,
    ));
    fx.resolver.set("tun.test", &[local()]);
    for h in [PUB_HOST, "wrong.pub.test"] {
        fx.resolver.set(h, &[local()]);
    }
    let elsewhere = fx.token("job-1", "user:alice", &["some-other-entry"]);
    let tun_token = fx.tunnel_token("job-1", "user:alice", &[&ids[4]]);
    let all: Vec<&str> = ids.iter().map(String::as_str).collect();
    let token = fx.token("job-1", "user:alice", &all);
    let pub_token = token.clone();
    Events {
        fx,
        up,
        redirect,
        echo,
        tls,
        ids,
        token,
        elsewhere,
        tun_token,
        pub_token,
    }
}

/// Allowed requests and relayed redirects emit no event; each refusal and failure emits one with its reason.
fn events_only_for_denied_and_failed(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let r = events_rig("events_only_for_denied_and_failed").await;
        let [up_id, loop_id, dead_id, redir_id, tun_id, pub_id] = r.ids.clone();
        let handle = plane.start(r.fx).await.expect("plane starts");
        let (w, obs) = (handle.workload, handle.obs.clone());
        let obs = obs.as_ref();
        assert_status(
            &get(w, &format!("/{up_id}/x?secret=1"), Some(&r.token)).await,
            200,
            "allowed",
        );
        let redir = get(w, &format!("/{redir_id}/x"), Some(&r.token)).await;
        assert_status(&redir, 302, "redirect is relayed");
        assert_eq!(r.redirect.hits(), 1);
        let bad = format!("/{up_id}/x?secret=1");
        assert_status(&get(w, &bad, Some(&r.elsewhere)).await, 403, "not admitted");
        assert_status(&get(w, &bad, Some("garbage")).await, 401, "invalid");
        assert_status(&get(w, &bad, None).await, 401, "none");
        assert_status(
            &get(w, &format!("/{loop_id}/x"), Some(&r.token)).await,
            403,
            "loop",
        );
        assert_status(
            &get(w, &format!("/{dead_id}/x"), Some(&r.token)).await,
            502,
            "dead",
        );
        let tls_port = r.tls.port();
        let good = format!("/{pub_id}/{PUB_HOST}:{tls_port}/x");
        assert_status(
            &get(w, &good, Some(&r.pub_token)).await,
            200,
            "public control",
        );
        let san = format!("/{pub_id}/wrong.pub.test:{tls_port}/x");
        assert_status(&get(w, &san, Some(&r.pub_token)).await, 502, "san mismatch");
        let not_admitted = expect_event(obs, &up_id, "not_admitted").await;
        assert_eq!(not_admitted.dest, dest_of(&r.up));
        assert_eq!(not_admitted.workload.as_deref(), Some("job-1"));
        assert_eq!(not_admitted.principal.as_deref(), Some("user:alice"));
        let invalid = expect_event(obs, &up_id, "invalid_token").await;
        assert_eq!(invalid.principal, None, "{invalid:?}");
        expect_event(obs, &up_id, "no_credential").await;
        expect_event(obs, &loop_id, "deny_list").await;
        expect_event(obs, &dead_id, "dial_failed").await;
        expect_event(obs, &pub_id, "tls_failed").await;
        assert_quiet_window(obs, &up_id, &redir_id, &r.up).await;
        cap_event(obs, w, &r.echo, &tun_id, &r.tun_token).await;
    }
    .boxed()
}

/// The ninth tunnel of an entry is refused and reported `cap_reached`.
async fn cap_event(obs: &dyn Observe, w: SocketAddr, echo: &Upstream, id: &str, token: &str) {
    let auth = format!("tun.test:{}", echo.port());
    let mut open = Vec::new();
    for _ in 0..TUNNEL_CAP {
        let r = connect_via(w, &auth, &[(TOKEN, token)])
            .await
            .expect("connect");
        assert_eq!(r.status, 200);
        open.push(r);
    }
    let r = connect_via(w, &auth, &[(TOKEN, token)])
        .await
        .expect("connect");
    assert_eq!(r.status, 503, "cap");
    expect_event(obs, id, "cap_reached").await;
}

fn requests(obs: &dyn Observe, entry: &str, outcome: &str) -> f64 {
    let series =
        format!("kubeclaw_broker_requests_total{{entry=\"{entry}\",outcome=\"{outcome}\"}}");
    metric(&obs.metrics(), &series)
}

fn gauge(obs: &dyn Observe, series: &str) -> f64 {
    metric(&obs.metrics(), series)
}

async fn wait_gauge(obs: &dyn Observe, series: &str, want: f64) -> bool {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if (gauge(obs, series) - want).abs() < 0.5 {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// One request and the delta of `outcome` it must cause on `entry`.
async fn expect_outcome(
    obs: &dyn Observe,
    (w, entry, outcome): (SocketAddr, &str, &str),
    req: RawReq,
    status: u16,
) {
    let before = requests(obs, entry, outcome);
    let r = send(w, req).await.expect("response");
    assert_status(&r, status, outcome);
    let after = requests(obs, entry, outcome);
    assert!(
        (after - before - 1.0).abs() < 0.5,
        "{entry} {outcome}: {before} -> {after}\n{}",
        obs.metrics()
    );
}

/// SPEC-DELTA pin: a public-route request refused because every DNS answer is denied does not move
/// `kubeclaw_broker_dns_denied_total`.
fn observe_today_public_dns_denied_not_counted(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let case = "observe_today_public_dns_denied_not_counted";
        let echo = spawn_tcp_echo().await;
        let mut fx = Fixtures::new();
        let lo = format!("lo-{}", slug(case));
        fx.entries
            .push(public_entry(&lo, &[PUB_HOST], &[echo.port()], true));
        fx.resolver
            .set(PUB_HOST, &[IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)]);
        let all = fx.token("job-1", "user:alice", &[&lo]);
        let resolver = fx.resolver.clone();
        let handle = plane.start(fx).await.expect("plane starts");
        let (w, obs) = (handle.workload, handle.obs.clone());
        let obs = obs.as_ref();
        let dns = "kubeclaw_broker_dns_denied_total";
        let dns_before = gauge(obs, dns);
        let denied_host = format!("/{lo}/{PUB_HOST}:{}/x", echo.port());
        // Control: the plane asked the resolver and refused (403), so the unchanged counter is not "never looked".
        let r = send(w, RawReq::get(&denied_host).token(&all))
            .await
            .expect("response");
        assert_status(&r, 403, "public denied answer");
        assert!(
            resolver.lookups(PUB_HOST) >= 1,
            "the resolver was not asked"
        );
        // SPEC-DELTA: spec assumed a public denied DNS answer moves the counter; today only the static path's
        // filtering resolver does, the public path (injected resolver) leaves it unchanged.
        assert!(
            (gauge(obs, dns) - dns_before).abs() < 0.5,
            "public moved {dns}"
        );
    }
    .boxed()
}

/// The request counters, the tunnel gauge, the token-rejection and DNS-denial counters move by the documented deltas.
fn metrics_families_and_outcomes(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let case = "metrics_families_and_outcomes";
        let id = entry_id(case);
        let (up, mut fx, token) = one(&id, Reply::Status(418, "teapot"), "s3cret-met").await;
        let dead = format!("dead-{}", slug(case));
        let mut e = host_entry(&dead, &up, Some("up-secret"), CredentialPosition::Header);
        set_host(&mut e, &local_ip().to_string(), closed_port());
        fx.entries.push(e);
        let echo = spawn_tcp_echo().await;
        let tun = format!("tun-{}", slug(case));
        fx.entries.push(tunnel_entry(&tun, "tun.test", echo.port()));
        let lo = format!("lo-{}", slug(case));
        fx.entries
            .push(public_entry(&lo, &[PUB_HOST], &[echo.port()], true));
        fx.resolver.set("tun.test", &[local()]);
        fx.resolver
            .set(PUB_HOST, &[IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)]);
        let loc = format!("loc-{}", slug(case));
        let mut e = host_entry(&loc, &up, Some("up-secret"), CredentialPosition::Header);
        set_host(&mut e, "localhost", up.port());
        fx.resolver
            .set("localhost", &[IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)]);
        fx.entries.push(e);
        let other = fx.token("job-1", "user:alice", &["some-other-entry"]);
        let all = fx.token("job-1", "user:alice", &[&dead, &lo, &loc]);
        let tun_tok = fx.tunnel_token("job-1", "user:alice", &[&tun]);
        let secrets = fx.secrets.clone();
        let handle = plane.start(fx).await.expect("plane starts");
        let (w, obs) = (handle.workload, handle.obs.clone());
        let obs = obs.as_ref();
        let req = |t: &str| RawReq::get(t);
        let teapot = req(&format!("/{id}/x")).token(&token);
        expect_outcome(obs, (w, &id, "ok"), teapot, 418).await;
        let unauth = req(&format!("/{id}/x"));
        expect_outcome(obs, (w, &id, "unauthenticated"), unauth, 401).await;
        let rejected = "kubeclaw_broker_token_rejections_total{reason=\"not_authorized\"}";
        let rej_before = gauge(obs, rejected);
        let denied = req(&format!("/{id}/x")).token(&other);
        expect_outcome(obs, (w, &id, "denied"), denied, 403).await;
        assert!(
            (gauge(obs, rejected) - rej_before - 1.0).abs() < 0.5,
            "{rejected}"
        );
        expect_outcome(obs, (w, "none", "not_found"), req("/no-such-entry/x"), 404).await;
        let closed = req(&format!("/{dead}/x")).token(&all);
        expect_outcome(obs, (w, &dead, "upstream_error"), closed, 502).await;
        let trav = req(&format!("/{id}/a/../b")).token(&token);
        expect_outcome(obs, (w, &id, "bad_request"), trav, 400).await;
        let big = req(&format!("/{id}/x")).method("POST").token(&token);
        let big = big.body(vec![b'a'; crate::contract::BODY_LIMIT_BYTES + 1]);
        expect_outcome(obs, (w, &id, "bad_request"), big, 413).await;
        secrets.set_unavailable(true);
        let down = req(&format!("/{id}/x")).token(&token);
        expect_outcome(obs, (w, &id, "error"), down, 503).await;
        secrets.set_unavailable(false);
        let dns = "kubeclaw_broker_dns_denied_total";
        let denied_host = format!("/{lo}/{PUB_HOST}:{}/x", echo.port());
        let r = send(w, req(&denied_host).token(&all))
            .await
            .expect("response");
        assert_status(&r, 403, "public denied answer");
        // Whether the public denial moves `dns` is `observe_today_public_dns_denied_not_counted`; the static delta below
        // is measured from after it.
        let dns_before = gauge(obs, dns);
        let r = send(w, req(&format!("/{loc}/x")).token(&all))
            .await
            .expect("response");
        assert_status(&r, 403, "static denied answer");
        assert!((gauge(obs, dns) - dns_before - 1.0).abs() < 0.5, "{dns}");
        let active = "kubeclaw_broker_tunnels_active";
        let before = gauge(obs, active);
        let auth = format!("tun.test:{}", echo.port());
        let t = connect_via(w, &auth, &[(TOKEN, &tun_tok)])
            .await
            .expect("connect");
        assert_eq!(t.status, 200);
        assert!(
            wait_gauge(obs, active, before + 1.0).await,
            "gauge did not rise"
        );
        drop(t);
        assert!(wait_gauge(obs, active, before).await, "gauge did not fall");
    }
    .boxed()
}

/// A `Host` entry stamping `secret` (stored under its own name) in `position`.
fn stamped(
    fx: &mut Fixtures,
    (id, up): (&str, &Upstream),
    secret: &str,
    position: CredentialPosition,
) {
    let name = format!("secret-of-{id}");
    fx.secrets.put_file(&name, "token", secret);
    fx.entries.push(host_entry(id, up, Some(&name), position));
}

/// Everything the secret-hygiene case must later search.
struct Hygiene {
    ids: Vec<String>,
    secrets: Vec<String>,
    tokens: Vec<String>,
}

fn assert_clean(obs: &dyn Observe, h: &Hygiene) {
    let mut texts = vec![("log_text".to_string(), obs.log_text())];
    for id in &h.ids {
        texts.push((format!("audit {id}"), obs.audit_lines(id).join("\n")));
        texts.push((format!("events {id}"), format!("{:?}", obs.events(id))));
    }
    for (what, text) in texts {
        for needle in h.secrets.iter().chain(&h.tokens) {
            assert!(
                !text.contains(needle.as_str()),
                "{needle} leaked into {what}"
            );
        }
    }
}

/// Header, query and named-header stamping succeed; an unreachable upstream, an upstream 101 and an unavailable store
/// fail; the dynamic route and the tunnel and WebSocket pipes run: no secret value and no token reaches any log line,
/// audit line or event.
fn no_stamped_credential_in_any_log_line(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let case = "no_stamped_credential_in_any_log_line";
        let id = |p: &str| format!("{p}-{}", slug(case));
        let ok_up = spawn_http(Reply::Ok).await;
        let up101 = spawn_http(Reply::Custom {
            status: 101,
            headers: vec![],
            body: vec![],
        })
        .await;
        let echo = spawn_tcp_echo().await;
        let wsup = spawn_ws_echo(None).await;
        let mut fx = Fixtures::new();
        let pki = Pki::new(&["api.acme.test"], &[]);
        let tls = spawn_tls(Reply::Ok, &pki).await;
        fx.ca_pem = Some(pki.ca_pem.clone());
        let (hdr, qry, named, dead, s101, wsid, tun) = (
            id("hdr"),
            id("qry"),
            id("named"),
            id("dead"),
            id("s101"),
            id("ws"),
            id("tun"),
        );
        stamped(
            &mut fx,
            (&hdr, &ok_up),
            "s3cret-hyg-hdr",
            CredentialPosition::Header,
        );
        let q = CredentialPosition::Query {
            param: "k".to_string(),
        };
        stamped(&mut fx, (&qry, &ok_up), "s3cret-hyg-qry", q);
        let n = CredentialPosition::NamedHeader {
            name: "x-api-key".to_string(),
        };
        stamped(&mut fx, (&named, &ok_up), "s3cret-hyg-named", n);
        stamped(
            &mut fx,
            (&s101, &up101),
            "s3cret-hyg-101",
            CredentialPosition::Header,
        );
        stamped(
            &mut fx,
            (&dead, &ok_up),
            "s3cret-hyg-dead",
            CredentialPosition::Header,
        );
        if let Destination::Host { port, .. } =
            &mut fx.entries.last_mut().expect("entry").destination
        {
            *port = closed_port();
        }
        fx.secrets
            .put_file("secret-of-ws", "token", "s3cret-hyg-ws");
        fx.entries
            .push(ws_entry(&wsid, &wsup, Some("secret-of-ws")));
        fx.entries.push(tunnel_entry(&tun, "tun.test", echo.port()));
        fx.resolver.set("tun.test", &[local()]);
        fx.resolver.set(&local_ip().to_string(), &[local()]);
        fx.resolver.set("api.acme.test", &[local()]);
        fx.service_policy = Some(dynamic_policy(tls.port()));
        let (owner, svc) = (Uuid::new_v4(), Uuid::new_v4());
        let desc = descriptor(
            owner,
            svc,
            "api.acme.test",
            tls.port(),
            ServicePosition::Bearer,
        );
        let binding = Some(kubeclaw_broker::HostBinding {
            host: "api.acme.test".to_string(),
            port: tls.port(),
        });
        fx.secrets
            .put_managed(managed_locator(owner, svc), "s3cret-hyg-dyn", binding);
        let stamped_ids = [&hdr, &qry, &named, &dead, &s101, &wsid];
        let ids: Vec<&str> = stamped_ids.iter().map(|s| s.as_str()).collect();
        let token = fx.token("job-1", "user:alice", &ids);
        let tun_token = fx.tunnel_token("job-1", "user:alice", &[&tun]);
        let svc_token = fx.user_token(owner, std::slice::from_ref(&desc), "turn-1");
        let store = fx.secrets.clone();
        let handle = plane.start(fx).await.expect("plane starts");
        let (w, obs) = (handle.workload, handle.obs.clone());
        for (entry, want) in [
            (&hdr, 200),
            (&qry, 200),
            (&named, 200),
            (&dead, 502),
            (&s101, 502),
        ] {
            let r = get(w, &format!("/{entry}/x?keep=1"), Some(&token)).await;
            assert_status(&r, want, entry);
        }
        let svc_path = format!("/s/{svc}/x");
        assert_status(&get(w, &svc_path, Some(&svc_token)).await, 200, "dynamic");
        store.set_unavailable(true);
        let r = get(w, &format!("/{hdr}/x"), Some(&token)).await;
        assert_status(&r, 503, "store unavailable");
        let r = get(w, &svc_path, Some(&svc_token)).await;
        assert_eq!(r.status, 503, "dynamic with the store down: {}", r.text());
        let v: serde_json::Value = serde_json::from_slice(&r.body).expect("coded JSON body");
        assert_eq!(v["error"], "secret store unavailable", "{v}");
        assert_eq!(v["code"], "secret_store_unavailable", "{v}");
        store.set_unavailable(false);
        let mut t = connect_via(
            w,
            &format!("tun.test:{}", echo.port()),
            &[(TOKEN, &tun_token)],
        )
        .await
        .expect("tunnel");
        assert_eq!(t.status, 200);
        echo_once(&mut t.stream).await;
        drop(t);
        let (resp, stream) = ws_handshake(w, &format!("/{wsid}/chat"), &[(TOKEN, &token)])
            .await
            .expect("ws");
        assert_eq!(resp.status, 101);
        drop(stream);
        wait_events(obs.as_ref(), &dead, 1).await;
        wait_audit(obs.as_ref(), &tun, "event=close")
            .await
            .expect("tunnel close");
        wait_audit(obs.as_ref(), &wsid, "event=close")
            .await
            .expect("ws close");
        let h = Hygiene {
            ids: stamped_ids
                .iter()
                .map(|s| (*s).clone())
                .chain([tun, format!("svc:{svc}")])
                .collect(),
            tokens: vec![token, tun_token, svc_token],
            secrets: ["hdr", "qry", "named", "101", "dead", "ws", "dyn"]
                .iter()
                .map(|s| format!("s3cret-hyg-{s}"))
                .collect(),
        };
        let seen_log = obs.log_text();
        for id in &h.ids {
            assert!(
                seen_log.contains(id.as_str()),
                "{id} absent from the log: nothing to search"
            );
        }
        assert_clean(obs.as_ref(), &h);
        assert!(
            !obs.audit_lines(&dead).is_empty() && !obs.events(&dead).is_empty(),
            "the failure left no trace to search"
        );
    }
    .boxed()
}

/// One shape of request on its own plane: an allowed request and a refused one; returns the entry id.
async fn isolated_run(plane: &dyn DataPlane, suffix: &str) -> (String, PlaneHandle) {
    let id = format!(
        "up-{}",
        slug(&format!("entry_ids_isolate_parallel_cases_{suffix}"))
    );
    let (_up, fx, token) = one(&id, Reply::Ok, "s3cret-iso").await;
    let handle = plane.start(fx).await.expect("plane starts");
    let w = handle.workload;
    assert_status(
        &get(w, &format!("/{id}/x"), Some(&token)).await,
        200,
        "allowed",
    );
    assert_status(&get(w, &format!("/{id}/x"), None).await, 401, "refused");
    wait_event_matching(handle.obs.as_ref(), &id, |e| e.reason == "no_credential")
        .await
        .expect("the refusal's event");
    (id, handle)
}

/// Two concurrent runs of one request shape, told apart only by the entry id, see only their own lines and events.
fn entry_ids_isolate_parallel_cases(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let ((a, ha), (b, hb)) = tokio::join!(isolated_run(plane, "a"), isolated_run(plane, "b"));
        for (own, other, h) in [(&a, &b, &ha), (&b, &a, &hb)] {
            let lines = h.obs.audit_lines(own);
            assert_eq!(lines.len(), 2, "{lines:#?}");
            for l in &lines {
                assert!(l.contains(&format!(" entry={own} ")), "{l}");
                assert!(!l.contains(other.as_str()), "{other} in {l}");
            }
            let events = h.obs.events(own);
            assert!(!events.is_empty());
            assert!(events.iter().all(|e| &e.entry == own), "{events:?}");
            assert!(h.obs.events(other).iter().all(|e| &e.entry == other));
        }
    }
    .boxed()
}

/// The reporter flushes at most every 200 ms (`egress_report::FLUSH_INTERVAL`) and delivers in batches, so after the
/// positive events were seen, hold a quiet window of three flush intervals, polling throughout: the redirect entry
/// stays at zero events and the allowed entry carries exactly the three denials, nothing else.
async fn assert_quiet_window(obs: &dyn Observe, up_id: &str, redir_id: &str, up: &Upstream) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(600);
    loop {
        let redirect = obs.events(redir_id);
        assert!(redirect.is_empty(), "a relayed 3xx emitted: {redirect:?}");
        let mut got: Vec<(String, String)> = obs
            .events(up_id)
            .into_iter()
            .map(|e| (e.reason, e.dest))
            .collect();
        got.sort();
        let dest = dest_of(up);
        let want: Vec<(String, String)> = ["invalid_token", "no_credential", "not_admitted"]
            .iter()
            .map(|r| ((*r).to_string(), dest.clone()))
            .collect();
        assert_eq!(got, want, "events of the allowed entry");
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::metric;

    const TEXT: &str = "# TYPE kubeclaw_broker_tunnels_active gauge\n\
kubeclaw_broker_tunnels_active 3\n\
kubeclaw_broker_requests_total{entry=\"a\",outcome=\"ok\"} 7\n\
kubeclaw_broker_requests_total{entry=\"a\",outcome=\"denied\"} 2\n";

    #[test]
    fn metric_reads_the_sample_of_the_series() {
        assert_eq!(metric(TEXT, "kubeclaw_broker_tunnels_active"), 3.0);
        let ok = "kubeclaw_broker_requests_total{entry=\"a\",outcome=\"ok\"}";
        assert_eq!(metric(TEXT, ok), 7.0);
    }

    #[test]
    fn metric_is_zero_when_absent_and_never_a_prefix_match() {
        assert_eq!(metric(TEXT, "kubeclaw_broker_dns_denied_total"), 0.0);
        assert_eq!(metric(TEXT, "kubeclaw_broker_tunnels"), 0.0);
        assert_eq!(metric("", "kubeclaw_broker_tunnels_active"), 0.0);
    }
}
