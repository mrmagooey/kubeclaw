//! The task target scope and the catalog request rules: every route, both planes. A request outside the scope is
//! refused `out_of_scope`, a request the rules refuse is `path_not_allowed`, and the refusal is the same status, body
//! and audit line wherever the decision runs.

use std::net::{IpAddr, Ipv4Addr};

use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use kubeclaw_broker::{CatalogEntry, CredentialPosition, Destination, ScopeClaim, ServicePosition};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::client::{connect_via, send, ws_echo_roundtrip, ws_handshake, RawReq, RawResp};
use crate::fixtures::{
    basic_proxy_auth, descriptor, host_entry, local_ip, managed_locator, public_entry, range_entry,
    root_of, scoped_claim, slug, tcp_entry, tunnel_entry, with_requests, ws_entry, Fixtures, Pki,
};
use crate::plane::{wait_audit, wait_event_matching, DataPlane, PlaneHandle};
use crate::runner::{Area, Case, Scope};
use crate::upstream::{
    spawn_http, spawn_http_at, spawn_tcp_echo, spawn_tls, spawn_tls_at, spawn_ws_echo, Reply,
    Upstream,
};

macro_rules! case {
    ($name:ident) => {
        Case {
            name: stringify!($name),
            area: Area::Scope,
            scope: Scope::All,
            run: |p| $name(p).boxed(),
        }
    };
}

/// A case that needs a second non-loopback IPv4 address on the host (an outside upstream whose connections are counted).
/// It lives in its own area and is run by the `*_scope_second_address` tests, which are ignored by default and fail when
/// the host has no such address.
macro_rules! observed {
    ($name:ident) => {
        Case {
            name: stringify!($name),
            area: Area::ScopeSecondAddress,
            scope: Scope::All,
            run: |p| $name(p).boxed(),
        }
    };
}

pub fn cases() -> Vec<Case> {
    vec![
        case!(scope_name_allowed_and_other_host_refused),
        case!(scope_port_refused),
        case!(scope_cidr_literal_range_entry),
        case!(scope_cidr_resolved_list_filtered),
        case!(scope_public_mixed_answer_filtered),
        case!(scope_dynamic_mixed_answer_filtered),
        observed!(scope_cidr_resolved_list_filtered_observed),
        observed!(scope_public_mixed_answer_filtered_observed),
        observed!(scope_dynamic_mixed_answer_filtered_observed),
        observed!(scope_pool_is_not_shared_with_unscoped_requests),
        case!(scope_ipv4_mapped_answer_is_checked_as_ipv4),
        case!(scope_ipv4_mapped_answer_on_public_and_dynamic),
        case!(scope_wildcard_never_matches_the_apex),
        case!(scope_path_rules_on_a_range_entry),
        case!(catalog_and_scope_rules_scope_refuses_first),
        case!(scope_port_refused_public_path),
        case!(scope_port_refused_dynamic),
        case!(scope_port_refused_connect),
        case!(hygiene_refused_on_websocket),
        case!(hygiene_refused_on_public_path),
        case!(hygiene_refused_on_dynamic),
        case!(scope_path_rules_allow_and_deny),
        case!(scope_public_path_name_and_rules),
        case!(scope_connect_needs_the_flag),
        case!(scope_tcp_connect_literal_and_name),
        case!(scope_websocket_handshake_is_path_matched),
        case!(scope_dynamic_service_outside_refused),
        case!(catalog_rules_allow_deny_and_default),
        case!(catalog_rules_deny_wins),
        case!(encoded_slash_refused),
        case!(encoded_dot_refused),
        case!(backslash_and_double_slash_refused),
        case!(percent_25_refused),
        case!(trailing_slash_is_a_different_path),
        case!(method_mismatch_refused),
        case!(method_override_header_removed),
        case!(refusal_is_403_with_the_fixed_body),
        case!(query_is_never_in_the_audit_line),
        case!(scoped_token_refused_by_the_tunnel_route),
        case!(unscoped_token_unchanged),
    ]
}

const NAME: &str = "api.scope.test";
const OTHER: &str = "other.scope.test";
const PUB_HOST: &str = "api.pub.test";
const PUB_OTHER: &str = "second.pub.test";
const TOKEN: &str = "x-kubeclaw-token";

const OUT_BODY: &str = "destination outside the task target scope";
const SCOPE_BODY: &str = "request not allowed by the task target scope";
const CATALOG_BODY: &str = "request not allowed by entry policy";

fn local() -> IpAddr {
    IpAddr::V4(local_ip())
}

fn host_target(host: &str, port: u16) -> Value {
    json!({"host": host, "ports": [port]})
}

fn with_rules(mut target: Value, rules: Value) -> Value {
    target["requests"] = rules;
    target
}

/// ` scope_root=<root>`: the tail of every line of a scoped token.
fn scope_tail(claim: &ScopeClaim) -> String {
    format!(" scope_root={}", root_of(claim))
}

/// The tail of a scope-layer `path_not_allowed` line.
fn rule_tail(claim: &ScopeClaim, method: &str, rule: &str) -> String {
    format!(
        " scope_root={} layer=scope method={method} rule={rule}",
        root_of(claim)
    )
}

/// A dynamic-service line names the turn before the scope fields.
fn dynamic_tail(tail: &str) -> String {
    format!(" turn=turn-1{tail}")
}

/// The tail of a catalog-layer `path_not_allowed` line of an unscoped token.
fn catalog_tail(method: &str, rule: &str) -> String {
    format!(" layer=catalog method={method} rule={rule}")
}

/// A `Host` entry dialling `host` (a name the resolver maps) on `up`'s port, with an optional catalog rule block.
fn named_entry(id: &str, host: &str, up: &Upstream, rules: Option<Value>) -> CatalogEntry {
    let mut e = host_entry(id, up, Some("up-secret"), CredentialPosition::Header);
    e.destination = Destination::Host {
        host: host.to_string(),
        port: up.port(),
    };
    match rules {
        Some(r) => with_requests(e, r),
        None => e,
    }
}

/// One plain-http `Host` entry named `sc-<case>` dialling `api.scope.test`; both names resolve to this host.
struct Static {
    id: String,
    up: Upstream,
    fx: Fixtures,
}

async fn static_setup(case: &str, rules: Option<Value>) -> Static {
    let id = format!("sc-{}", slug(case));
    let up = spawn_http(Reply::Ok).await;
    let mut fx = Fixtures::new();
    fx.secrets.put_file("up-secret", "token", "s3cret-scope");
    fx.resolver.set(NAME, &[local()]);
    fx.resolver.set(OTHER, &[local()]);
    fx.entries.push(named_entry(&id, NAME, &up, rules));
    Static { id, up, fx }
}

fn get(id: &str, tail: &str, token: &str) -> RawReq {
    RawReq::get(&format!("/{id}{tail}")).token(token)
}

async fn status_of(h: &PlaneHandle, req: RawReq) -> RawResp {
    send(h.workload, req).await.expect("response")
}

async fn allowed(h: &PlaneHandle, req: RawReq, what: &str) {
    let resp = status_of(h, req).await;
    assert_eq!(resp.status, 200, "{what}: {}", resp.text());
    assert_eq!(resp.text(), "up-ok", "{what}");
}

/// A refusal: 403, the exact body, an audit line of `entry` that ends `reason=<reason><tail>` and a reported event.
async fn refused(
    h: &PlaneHandle,
    entry: &str,
    req: RawReq,
    body: &str,
    reason: &str,
    tail: &str,
    what: &str,
) {
    let is_head = req.method == "HEAD";
    let resp = status_of(h, req).await;
    assert_eq!(resp.status, 403, "{what}: {}", resp.text());
    // A HEAD answer carries the head of the refusal and no body.
    let want = if is_head { "" } else { body };
    assert_eq!(resp.text(), want, "{what}");
    assert_audit_refusal(h, entry, reason, tail, what).await;
}

async fn assert_audit_refusal(h: &PlaneHandle, entry: &str, reason: &str, tail: &str, what: &str) {
    let needle = format!("reason={reason}{tail}");
    let line = wait_audit(h.obs.as_ref(), entry, &needle)
        .await
        .unwrap_or_else(|| {
            panic!(
                "{what}: no audit line with {needle:?}: {:#?}",
                h.obs.audit_lines(entry)
            )
        });
    assert!(line.ends_with(&needle), "{what}: {line}");
    assert!(line.contains("decision=denied"), "{what}: {line}");
    assert!(
        wait_event_matching(h.obs.as_ref(), entry, |e| e.reason == reason)
            .await
            .is_some(),
        "{what}: no {reason} event for {entry}"
    );
}

/// What the upstream saw: header names, lower case.
fn seen_header_names(up: &Upstream) -> Vec<String> {
    up.seen()
        .iter()
        .flat_map(|s| s.headers.iter().map(|(k, _)| k.clone()))
        .collect()
}

// ------------------------------------------------------------------------------------------------ the scope

/// A name target admits its own name; every other name is out of scope, refused before any dial, with the fixed body
/// and a line that ends with the scope root.
fn scope_name_allowed_and_other_host_refused(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scope_name_allowed_and_other_host_refused";
        let mut s = static_setup(name, None).await;
        let other_id = format!("other-{}", slug(name));
        s.fx.entries
            .push(named_entry(&other_id, OTHER, &s.up, None));
        let claim = scoped_claim(json!([host_target(NAME, s.up.port())]));
        let token =
            s.fx.mint_scoped("job-1", "user:alice", &[&s.id, &other_id], &claim);
        let handle = plane.start(s.fx).await.expect("plane starts");
        allowed(&handle, get(&s.id, "/v1/x?q=1", &token), "in scope").await;
        assert_eq!(s.up.seen()[0].target, "/v1/x?q=1");
        let line = wait_audit(
            handle.obs.as_ref(),
            &s.id,
            &format!("decision=allowed reason=-{}", scope_tail(&claim)),
        )
        .await
        .expect("the allowed line ends with the scope root");
        assert!(line.ends_with(&scope_tail(&claim)), "{line}");
        refused(
            &handle,
            &other_id,
            get(&other_id, "/v1/x", &token),
            OUT_BODY,
            "out_of_scope",
            &scope_tail(&claim),
            "other name",
        )
        .await;
        assert_eq!(s.up.hits(), 1, "an out-of-scope destination was dialled");
    }
    .boxed()
}

/// A port outside the target's `ports` is out of scope, and so is any port when `ports` is absent (the default is 80
/// and 443).
fn scope_port_refused(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scope_port_refused";
        let s = static_setup(name, None).await;
        let ok = scoped_claim(json!([host_target(NAME, s.up.port())]));
        let wrong = scoped_claim(json!([host_target(NAME, closed_neighbour(s.up.port()))]));
        let default = scoped_claim(json!([{"host": NAME}]));
        let tok = |c: &ScopeClaim| s.fx.mint_scoped("job-1", "user:alice", &[&s.id], c);
        let (ok_t, wrong_t, default_t) = (tok(&ok), tok(&wrong), tok(&default));
        let handle = plane.start(s.fx).await.expect("plane starts");
        allowed(&handle, get(&s.id, "/x", &ok_t), "listed port").await;
        refused(
            &handle,
            &s.id,
            get(&s.id, "/x", &wrong_t),
            OUT_BODY,
            "out_of_scope",
            &scope_tail(&wrong),
            "unlisted port",
        )
        .await;
        refused(
            &handle,
            &s.id,
            get(&s.id, "/x", &default_t),
            OUT_BODY,
            "out_of_scope",
            &scope_tail(&default),
            "default ports",
        )
        .await;
        assert_eq!(s.up.hits(), 1, "an out-of-scope port was dialled");
    }
    .boxed()
}

/// Any port that is not `port`.
fn closed_neighbour(port: u16) -> u16 {
    if port == 65535 {
        port - 1
    } else {
        port + 1
    }
}

/// A `cidr` target admits a `Range` entry's literal address inside it and refuses one outside it.
fn scope_cidr_literal_range_entry(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scope_cidr_literal_range_entry";
        let id = format!("rng-{}", slug(name));
        let up = spawn_http(Reply::Ok).await;
        let mut fx = Fixtures::new();
        fx.secrets.put_file("up-secret", "token", "s3cret-range");
        fx.entries
            .push(range_entry(&id, &up, CredentialPosition::Header));
        let inside =
            scoped_claim(json!([{"cidr": format!("{}/32", local_ip()), "ports": [up.port()]}]));
        let outside = scoped_claim(json!([{"cidr": "198.51.100.0/24", "ports": [up.port()]}]));
        let (t_in, t_out) = (
            fx.mint_scoped("job-1", "user:alice", &[&id], &inside),
            fx.mint_scoped("job-1", "user:alice", &[&id], &outside),
        );
        let handle = plane.start(fx).await.expect("plane starts");
        let path = format!("/{}:{}/rest", local_ip(), up.port());
        allowed(&handle, get(&id, &path, &t_in), "inside the cidr").await;
        refused(
            &handle,
            &id,
            get(&id, &path, &t_out),
            OUT_BODY,
            "out_of_scope",
            &scope_tail(&outside),
            "outside the cidr",
        )
        .await;
        assert_eq!(up.hits(), 1, "an out-of-scope address was dialled");
    }
    .boxed()
}

/// Another non-loopback IPv4 address of this host (a bridge, a second interface), if there is one.
fn other_local_ip() -> Option<Ipv4Addr> {
    static OTHER: std::sync::OnceLock<Option<Ipv4Addr>> = std::sync::OnceLock::new();
    *OTHER.get_or_init(|| {
        let out = std::process::Command::new("ip")
            .args(["-4", "-o", "addr", "show"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let words: Vec<&str> = text.split_whitespace().collect();
        words
            .windows(2)
            .filter(|w| w[0] == "inet")
            .filter_map(|w| w[1].split('/').next()?.parse::<Ipv4Addr>().ok())
            .find(|ip| !ip.is_loopback() && *ip != local_ip())
    })
}

/// Two upstreams of ONE port on two addresses of this host: `inside` on `local_ip()` and `outside` on another address,
/// so a connection counted by `outside` proves the broker dialled an address it should not. Without a second address
/// there is no outside upstream (the case then proves less and says so on stderr).
struct Mixed {
    inside: Upstream,
    outside: Option<Upstream>,
    /// The address a mixed answer lists beside `local_ip()`.
    outside_ip: IpAddr,
}

async fn mixed(case: &str, pki: Option<&Pki>, observed: bool) -> Mixed {
    let other = other_local_ip();
    if observed {
        assert!(
            other.is_some(),
            "{case} needs a second non-loopback IPv4 address on this host"
        );
    }
    let Some(other) = other.filter(|_| observed) else {
        // The outside address is unroutable: a dial to it hangs, so a request that completes quickly never dialled it.
        let inside = match pki {
            Some(p) => spawn_tls(Reply::Ok, p).await,
            None => spawn_http(Reply::Ok).await,
        };
        return Mixed {
            inside,
            outside: None,
            outside_ip: IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)),
        };
    };
    let (outside, inside) = match pki {
        Some(p) => {
            let o = spawn_tls_at(Reply::Ok, p, other, 0).await;
            let i = spawn_tls_at(Reply::Ok, p, local_ip(), o.port()).await;
            (o, i)
        }
        None => {
            let o = spawn_http_at(Reply::Ok, other, 0).await;
            let i = spawn_http_at(Reply::Ok, local_ip(), o.port()).await;
            (o, i)
        }
    };
    Mixed {
        inside,
        outside: Some(outside),
        outside_ip: IpAddr::V4(other),
    }
}

impl Mixed {
    /// The outside upstream saw no connection at all (checked after the dial had time to land).
    async fn assert_outside_untouched(&self, what: &str) {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        if let Some(o) = &self.outside {
            assert_eq!(
                o.connections(),
                0,
                "{what}: the outside address was dialled"
            );
        }
    }
}

/// `entry`'s `allow_private_cidrs` also opens `ip` (a private or shared address is closed to a public entry otherwise).
fn open_address(e: &mut CatalogEntry, ip: IpAddr) {
    if let (Destination::Public { public }, IpAddr::V4(v4)) = (&mut e.destination, ip) {
        if kubeclaw_broker::dynamic::private_shared_space()
            .iter()
            .any(|n| n.contains(&v4))
        {
            public
                .allow_private_cidrs
                .push(format!("{v4}/32").parse().unwrap());
        }
    }
}

/// A name the scope admits only through a `cidr` target is dialled on the resolved addresses inside it alone: the
/// answer `[<outside address>, <this host>]` is filtered to this host and the outside address gets no connection, and a
/// scope whose cidr holds neither is out of scope.
fn scope_cidr_resolved_list_filtered(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move { scope_cidr_resolved_list_filtered_run(plane, false).await }.boxed()
}

fn scope_cidr_resolved_list_filtered_observed(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move { scope_cidr_resolved_list_filtered_run(plane, true).await }.boxed()
}

async fn scope_cidr_resolved_list_filtered_run(plane: &dyn DataPlane, observed: bool) {
    let name = if observed {
        "scope_cidr_resolved_list_filtered_observed"
    } else {
        "scope_cidr_resolved_list_filtered"
    };
    let m = mixed(name, None, observed).await;
    let id = format!("multi-{}", slug(name));
    let up = &m.inside;
    let mut fx = Fixtures::new();
    fx.secrets.put_file("up-secret", "token", "s3cret-scope");
    fx.entries
        .push(named_entry(&id, "multi.scope.test", up, None));
    fx.resolver
        .set("multi.scope.test", &[m.outside_ip, local()]);
    let port = up.port();
    let inside = scoped_claim(json!([{"cidr": format!("{}/32", local_ip()), "ports": [port]}]));
    let neither = scoped_claim(json!([{"cidr": "192.0.2.0/24", "ports": [port]}]));
    let (t_in, t_none) = (
        fx.mint_scoped("job-1", "user:alice", &[&id], &inside),
        fx.mint_scoped("job-1", "user:alice", &[&id], &neither),
    );
    let handle = plane.start(fx).await.expect("plane starts");
    let started = std::time::Instant::now();
    allowed(&handle, get(&id, "/x", &t_in), "filtered list").await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "a dial waited on the outside address"
    );
    assert_eq!(up.hits(), 1, "the in-scope address was not dialled");
    m.assert_outside_untouched("filtered list").await;
    refused(
        &handle,
        &id,
        get(&id, "/x", &t_none),
        OUT_BODY,
        "out_of_scope",
        &scope_tail(&neither),
        "empty filtered list",
    )
    .await;
    m.assert_outside_untouched("empty filtered list").await;
    assert_eq!(up.hits(), 1);
}

/// The same filtering on the public one-shot client (a TLS upstream).
fn scope_public_mixed_answer_filtered(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move { scope_public_mixed_answer_filtered_run(plane, false).await }.boxed()
}

fn scope_public_mixed_answer_filtered_observed(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move { scope_public_mixed_answer_filtered_run(plane, true).await }.boxed()
}

async fn scope_public_mixed_answer_filtered_run(plane: &dyn DataPlane, observed: bool) {
    let name = if observed {
        "scope_public_mixed_answer_filtered_observed"
    } else {
        "scope_public_mixed_answer_filtered"
    };
    let pki = Pki::new(&[PUB_HOST], &[]);
    let m = mixed(name, Some(&pki), observed).await;
    let port = m.inside.port();
    let mut fx = Fixtures::new();
    fx.ca_pem = Some(pki.ca_pem.clone());
    fx.resolver.set(PUB_HOST, &[m.outside_ip, local()]);
    let id = format!("pub-{}", slug(name));
    let mut e = public_entry(&id, &[PUB_HOST], &[port], true);
    open_address(&mut e, m.outside_ip);
    fx.entries.push(e);
    let claim = scoped_claim(json!([{"cidr": format!("{}/32", local_ip()), "ports": [port]}]));
    let token = fx.mint_scoped("job-1", "user:alice", &[&id], &claim);
    let handle = plane.start(fx).await.expect("plane starts");
    let started = std::time::Instant::now();
    allowed(
        &handle,
        get(&id, &format!("/{PUB_HOST}:{port}/v1/ping"), &token),
        "filtered list",
    )
    .await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "a dial waited on the outside address"
    );
    assert_eq!(m.inside.hits(), 1, "the in-scope address was not dialled");
    m.assert_outside_untouched("public filtered list").await;
}

/// The same filtering on the dynamic one-shot client (a TLS upstream).
fn scope_dynamic_mixed_answer_filtered(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move { scope_dynamic_mixed_answer_filtered_run(plane, false).await }.boxed()
}

fn scope_dynamic_mixed_answer_filtered_observed(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move { scope_dynamic_mixed_answer_filtered_run(plane, true).await }.boxed()
}

async fn scope_dynamic_mixed_answer_filtered_run(plane: &dyn DataPlane, observed: bool) {
    let name = if observed {
        "scope_dynamic_mixed_answer_filtered_observed"
    } else {
        "scope_dynamic_mixed_answer_filtered"
    };
    let host = super::dynamic::HOST;
    let pki = Pki::new(&[host], &[]);
    let m = mixed(name, Some(&pki), observed).await;
    let port = m.inside.port();
    let mut fx = Fixtures::new();
    fx.ca_pem = Some(pki.ca_pem.clone());
    fx.resolver.set(host, &[m.outside_ip, local()]);
    let mut policy = crate::fixtures::dynamic_policy(port);
    if let IpAddr::V4(v4) = m.outside_ip {
        if kubeclaw_broker::dynamic::private_shared_space()
            .iter()
            .any(|n| n.contains(&v4))
        {
            policy
                .allow_private_cidrs
                .push(format!("{v4}/32").parse().unwrap());
        }
    }
    fx.service_policy = Some(policy);
    let (owner, svc) = (Uuid::new_v4(), Uuid::new_v4());
    let desc = descriptor(owner, svc, host, port, ServicePosition::Bearer);
    fx.secrets.put_managed(
        managed_locator(owner, svc),
        "sk-user-key",
        Some(kubeclaw_broker::HostBinding {
            host: host.to_string(),
            port,
        }),
    );
    let claim = scoped_claim(json!([{"cidr": format!("{}/32", local_ip()), "ports": [port]}]));
    let token = fx.user_token_scoped(owner, &[desc], "turn-1", &claim);
    let handle = plane.start(fx).await.expect("plane starts");
    let started = std::time::Instant::now();
    allowed(
        &handle,
        RawReq::get(&format!("/s/{svc}/v1/x")).token(&token),
        "filtered list",
    )
    .await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "a dial waited on the outside address"
    );
    assert_eq!(m.inside.hits(), 1, "the in-scope address was not dialled");
    m.assert_outside_untouched("dynamic filtered list").await;
}

/// A scoped request never rides a pooled connection of an unscoped one, and the other way round: three back-to-back
/// requests to one entry with different answers land on the address each was allowed, and the scoped one opens a fresh
/// dial to its in-scope address only.
fn scope_pool_is_not_shared_with_unscoped_requests(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scope_pool_is_not_shared_with_unscoped_requests";
        let m = mixed(name, None, true).await;
        let outside = m
            .outside
            .as_ref()
            .expect("an observed rig has an outside upstream");
        let inside = &m.inside;
        let id = format!("pool-{}", slug(name));
        let mut fx = Fixtures::new();
        fx.secrets.put_file("up-secret", "token", "s3cret-scope");
        fx.entries
            .push(named_entry(&id, "pool.scope.test", inside, None));
        fx.resolver.set("pool.scope.test", &[m.outside_ip]);
        let claim = scoped_claim(json!([{
            "cidr": format!("{}/32", local_ip()), "ports": [inside.port()]
        }]));
        let scoped = fx.mint_scoped("job-1", "user:alice", &[&id], &claim);
        let plain = fx.token("job-1", "user:alice", &[&id]);
        let resolver = fx.resolver.clone();
        let handle = plane.start(fx).await.expect("plane starts");
        allowed(&handle, get(&id, "/x", &plain), "unscoped, outside answer").await;
        assert_eq!((inside.hits(), outside.hits()), (0, 1));
        let outside_conns = outside.connections();
        resolver.set("pool.scope.test", &[m.outside_ip, local()]);
        allowed(&handle, get(&id, "/x", &scoped), "scoped").await;
        assert_eq!(
            (inside.hits(), outside.hits()),
            (1, 1),
            "the scoped request reused a pooled connection"
        );
        assert_eq!(
            outside.connections(),
            outside_conns,
            "the scoped request dialled the outside address"
        );
        allowed(&handle, get(&id, "/x", &plain), "unscoped again").await;
        assert_eq!(
            (inside.hits(), outside.hits()),
            (1, 2),
            "the unscoped request reused the scoped connection"
        );
    }
    .boxed()
}

/// An IPv4-mapped IPv6 answer is never admitted by a `::/32` target and never dialled: the broker's address policy
/// refuses a non-IPv4 answer outright (`not_ipv4`, before the scope's address filter), whatever the scope says, so
/// the mapped form cannot be used to reach an IPv4 address through a v6 target.
fn scope_ipv4_mapped_answer_is_checked_as_ipv4(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scope_ipv4_mapped_answer_is_checked_as_ipv4";
        let mut s = static_setup(name, None).await;
        let id = format!("map-{}", slug(name));
        s.fx.entries
            .push(named_entry(&id, "mapped.scope.test", &s.up, None));
        s.fx.resolver.set(
            "mapped.scope.test",
            &[IpAddr::V6(local_ip().to_ipv6_mapped())],
        );
        let port = s.up.port();
        let v6 = scoped_claim(json!([{"cidr": "::/32", "ports": [port]}]));
        let v4 = scoped_claim(json!([{"cidr": format!("{}/32", local_ip()), "ports": [port]}]));
        let (t6, t4) = (
            s.fx.mint_scoped("job-1", "user:alice", &[&id], &v6),
            s.fx.mint_scoped("job-1", "user:alice", &[&id], &v4),
        );
        let handle = plane.start(s.fx).await.expect("plane starts");
        for (what, token) in [("::/32 target", &t6), ("its IPv4 cidr", &t4)] {
            let resp = status_of(&handle, get(&id, "/x", token)).await;
            assert_eq!(resp.status, 403, "{what}: {}", resp.text());
            assert_eq!(resp.text(), "destination not allowed", "{what}");
        }
        assert_eq!(s.up.hits(), 0, "a mapped address was dialled");
        assert!(
            wait_audit(handle.obs.as_ref(), &id, "reason=not_ipv4")
                .await
                .is_some(),
            "{:#?}",
            handle.obs.audit_lines(&id)
        );
    }
    .boxed()
}

/// The public and dynamic routes also never reach the scope's IPv4-mapped fold: their address policy refuses a mapped
/// AAAA answer first (public: `not_ipv4`, 403 `destination not allowed`; dynamic: the coded 403 `destination_denied`),
/// under a `::/32` target and under the IPv4 cidr alike, and nothing is dialled.
fn scope_ipv4_mapped_answer_on_public_and_dynamic(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let mapped = IpAddr::V6(local_ip().to_ipv6_mapped());
        let cidrs = |port: u16| {
            [
                scoped_claim(json!([{"cidr": "::/32", "ports": [port]}])),
                scoped_claim(json!([{"cidr": format!("{}/32", local_ip()), "ports": [port]}])),
            ]
        };
        let (fx, id, up) = public_rig("scope_ipv4_mapped_answer_on_public_and_dynamic").await;
        fx.resolver.set(PUB_HOST, &[mapped]);
        let port = up.port();
        let claims = cidrs(port);
        let tokens: Vec<String> = claims
            .iter()
            .map(|c| fx.mint_scoped("job-1", "user:alice", &[&id], c))
            .collect();
        let handle = plane.start(fx).await.expect("plane starts");
        for (claim, token) in claims.iter().zip(&tokens) {
            let path = format!("/{PUB_HOST}:{port}/v1/ping");
            let resp = status_of(&handle, get(&id, &path, token)).await;
            assert_eq!(resp.status, 403, "public: {}", resp.text());
            assert_eq!(resp.text(), "destination not allowed", "public");
            let needle = format!("reason=not_ipv4{}", scope_tail(claim));
            assert!(
                wait_audit(handle.obs.as_ref(), &id, &needle)
                    .await
                    .is_some(),
                "public: {:#?}",
                handle.obs.audit_lines(&id)
            );
        }
        assert_eq!(up.connections(), 0, "a mapped address was dialled (public)");
        drop(handle);

        let s = super::dynamic::setup(Reply::Ok, ServicePosition::Bearer, "").await;
        s.fx.resolver.set(super::dynamic::HOST, &[mapped]);
        let claims = cidrs(s.up.port());
        let tokens: Vec<String> = claims
            .iter()
            .map(|c| {
                s.fx.user_token_scoped(s.owner, std::slice::from_ref(&s.desc), "turn-1", c)
            })
            .collect();
        let handle = plane.start(s.fx).await.expect("plane starts");
        for token in &tokens {
            let resp = status_of(
                &handle,
                RawReq::get(&format!("/s/{}/v1/x", s.svc)).token(token),
            )
            .await;
            assert_eq!(resp.status, 403, "dynamic: {}", resp.text());
            let v: serde_json::Value = serde_json::from_slice(&resp.body).expect("coded JSON body");
            assert_eq!(v["code"], "destination_denied", "{v}");
        }
        assert_eq!(
            s.up.connections(),
            0,
            "a mapped address was dialled (dynamic)"
        );
    }
    .boxed()
}

/// `*.t.test` admits `a.t.test` and `b.a.t.test` and never the apex `t.test`.
fn scope_wildcard_never_matches_the_apex(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scope_wildcard_never_matches_the_apex";
        let mut s = static_setup(name, None).await;
        let port = s.up.port();
        let mut ids = Vec::new();
        for (i, host) in ["a.t.test", "b.a.t.test", "t.test"].iter().enumerate() {
            let id = format!("w{i}-{}", slug(name));
            s.fx.entries.push(named_entry(&id, host, &s.up, None));
            s.fx.resolver.set(host, &[local()]);
            ids.push(id);
        }
        let claim = scoped_claim(json!([{"host": "*.t.test", "ports": [port]}]));
        let creds: Vec<&str> = ids.iter().map(String::as_str).collect();
        let token = s.fx.mint_scoped("job-1", "user:alice", &creds, &claim);
        let handle = plane.start(s.fx).await.expect("plane starts");
        allowed(&handle, get(&ids[0], "/x", &token), "a.t.test").await;
        allowed(&handle, get(&ids[1], "/x", &token), "b.a.t.test").await;
        refused(
            &handle,
            &ids[2],
            get(&ids[2], "/x", &token),
            OUT_BODY,
            "out_of_scope",
            &scope_tail(&claim),
            "the apex",
        )
        .await;
        assert_eq!(s.up.hits(), 2);
    }
    .boxed()
}

/// A scope target's `requests` apply to a `Range` entry too (a Range entry has no catalog rules of its own).
fn scope_path_rules_on_a_range_entry(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scope_path_rules_on_a_range_entry";
        let id = format!("rng-{}", slug(name));
        let up = spawn_http(Reply::Ok).await;
        let mut fx = Fixtures::new();
        fx.secrets.put_file("up-secret", "token", "s3cret-range");
        fx.entries
            .push(range_entry(&id, &up, CredentialPosition::Header));
        let claim = scoped_claim(json!([with_rules(
            json!({"cidr": format!("{}/32", local_ip()), "ports": [up.port()]}),
            api_rules()
        )]));
        let token = fx.mint_scoped("job-1", "user:alice", &[&id], &claim);
        let handle = plane.start(fx).await.expect("plane starts");
        let at = |tail: &str| format!("/{}:{}{tail}", local_ip(), up.port());
        allowed(&handle, get(&id, &at("/v1/items"), &token), "allowed path").await;
        for (what, path, rule) in [
            ("deny rule", "/v1/admin/x", "deny:0"),
            ("allow miss", "/other", "allow-miss"),
        ] {
            refused(
                &handle,
                &id,
                get(&id, &at(path), &token),
                SCOPE_BODY,
                "path_not_allowed",
                &rule_tail(&claim, "GET", rule),
                what,
            )
            .await;
        }
        assert_eq!(up.hits(), 1, "a refused request was dialled");
    }
    .boxed()
}

/// An entry with catalog rules under a scope with rules: the scope's rules are read first (scope layer), the entry's
/// next (catalog layer), and a request both refuse is the scope's.
fn catalog_and_scope_rules_scope_refuses_first(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "catalog_and_scope_rules_scope_refuses_first";
        let s = static_setup(
            name,
            Some(json!({"deny": [
                {"methods": ["*"], "path": "/v1/blocked"},
                {"methods": ["*"], "path": "/v1/admin/**"}
            ]})),
        )
        .await;
        let claim = scoped_claim(json!([with_rules(
            host_target(NAME, s.up.port()),
            api_rules()
        )]));
        let token = s.fx.mint_scoped("job-1", "user:alice", &[&s.id], &claim);
        let handle = plane.start(s.fx).await.expect("plane starts");
        allowed(&handle, get(&s.id, "/v1/items", &token), "both allow").await;
        refused(
            &handle,
            &s.id,
            get(&s.id, "/v1/blocked", &token),
            CATALOG_BODY,
            "path_not_allowed",
            &format!(
                " scope_root={} layer=catalog method=GET rule=deny:1",
                root_of(&claim)
            ),
            "only the catalog refuses",
        )
        .await;
        refused(
            &handle,
            &s.id,
            get(&s.id, "/other", &token),
            SCOPE_BODY,
            "path_not_allowed",
            &rule_tail(&claim, "GET", "allow-miss"),
            "only the scope refuses",
        )
        .await;
        refused(
            &handle,
            &s.id,
            get(&s.id, "/v1/admin/x", &token),
            SCOPE_BODY,
            "path_not_allowed",
            &rule_tail(&claim, "GET", "deny:0"),
            "both refuse: the scope's layer",
        )
        .await;
        assert_eq!(s.up.hits(), 1);
    }
    .boxed()
}

fn api_rules() -> Value {
    json!({
        "allow": [{"methods": ["GET"], "path": "/v1/**"}],
        "deny": [{"methods": ["*"], "path": "/v1/admin/**"}]
    })
}

/// A target's `requests`: deny wins, an allow list admits only its matches, the refusal names the layer, the method and
/// the rule, and nothing is dialled.
fn scope_path_rules_allow_and_deny(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scope_path_rules_allow_and_deny";
        let s = static_setup(name, None).await;
        let claim = scoped_claim(json!([with_rules(
            host_target(NAME, s.up.port()),
            api_rules()
        )]));
        let token = s.fx.mint_scoped("job-1", "user:alice", &[&s.id], &claim);
        let handle = plane.start(s.fx).await.expect("plane starts");
        allowed(&handle, get(&s.id, "/v1/items", &token), "allowed path").await;
        for (what, method, path, rule) in [
            ("deny rule", "GET", "/v1/admin/x", "deny:0"),
            ("allow miss path", "GET", "/other", "allow-miss"),
            ("allow miss method", "POST", "/v1/items", "allow-miss"),
        ] {
            let req = get(&s.id, path, &token).method(method);
            refused(
                &handle,
                &s.id,
                req,
                SCOPE_BODY,
                "path_not_allowed",
                &rule_tail(&claim, method, rule),
                what,
            )
            .await;
        }
        assert_eq!(s.up.hits(), 1, "a refused request was dialled");
    }
    .boxed()
}

/// The public path form `/<entry>/<host>:<port>/<path>`: the name is checked against the scope and the rules read the
/// path after the destination. The upstream is TLS, so the in-scope request is the scoped one-shot client's real dial.
fn scope_public_path_name_and_rules(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scope_public_path_name_and_rules";
        let pki = Pki::new(&[PUB_HOST, PUB_OTHER], &[]);
        let up = spawn_tls(Reply::Ok, &pki).await;
        let mut fx = Fixtures::new();
        fx.ca_pem = Some(pki.ca_pem.clone());
        for h in [PUB_HOST, PUB_OTHER] {
            fx.resolver.set(h, &[local()]);
        }
        let id = format!("pub-{}", slug(name));
        fx.entries.push(public_entry(
            &id,
            &[PUB_HOST, PUB_OTHER],
            &[up.port()],
            true,
        ));
        let port = up.port();
        let plain = scoped_claim(json!([host_target(PUB_HOST, port)]));
        let rules = scoped_claim(json!([with_rules(
            host_target(PUB_HOST, port),
            json!({"allow": [{"methods": ["GET"], "path": "/v1/ping"}]})
        )]));
        let (t_plain, t_rules) = (
            fx.mint_scoped("job-1", "user:alice", &[&id], &plain),
            fx.mint_scoped("job-1", "user:alice", &[&id], &rules),
        );
        let handle = plane.start(fx).await.expect("plane starts");
        let at = |host: &str, tail: &str| format!("/{host}:{port}{tail}");
        allowed(
            &handle,
            get(&id, &at(PUB_HOST, "/v1/ping?z=1"), &t_plain),
            "in scope",
        )
        .await;
        assert_eq!(up.seen()[0].target, "/v1/ping?z=1");
        refused(
            &handle,
            &id,
            get(&id, &at(PUB_OTHER, "/v1/ping"), &t_plain),
            OUT_BODY,
            "out_of_scope",
            &scope_tail(&plain),
            "name outside the scope",
        )
        .await;
        allowed(
            &handle,
            get(&id, &at(PUB_HOST, "/v1/ping"), &t_rules),
            "rule allows",
        )
        .await;
        refused(
            &handle,
            &id,
            get(&id, &at(PUB_HOST, "/v1/other"), &t_rules),
            SCOPE_BODY,
            "path_not_allowed",
            &rule_tail(&rules, "GET", "allow-miss"),
            "rule refuses",
        )
        .await;
        assert_eq!(up.hits(), 2, "a refused request was dialled");
    }
    .boxed()
}

// ------------------------------------------------------------------------------------------------ CONNECT

/// The audit line of a CONNECT refusal: its entry is not known (`unknown`), so the line is found by the scope root.
async fn connect_refusal_line(h: &PlaneHandle, claim: &ScopeClaim, what: &str) -> String {
    let root = root_of(claim);
    wait_audit(h.obs.as_ref(), "unknown", &format!("scope_root={root}"))
        .await
        .unwrap_or_else(|| panic!("{what}: no CONNECT refusal line for {root}"))
}

async fn echo(stream: &mut tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream.write_all(b"hello").await.expect("write");
    let mut buf = [0u8; 5];
    tokio::time::timeout(crate::plane::WAIT, stream.read_exact(&mut buf))
        .await
        .expect("echo within WAIT")
        .expect("echo read");
    assert_eq!(&buf, b"hello");
}

/// A CONNECT has no path, so a target with `requests` admits it only with `connect: true`; a target without rules
/// admits it. An authority outside the scope is refused with an empty body.
fn scope_connect_needs_the_flag(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scope_connect_needs_the_flag";
        let up = spawn_tcp_echo().await;
        let mut fx = Fixtures::new();
        let id = format!("pub-{}", slug(name));
        fx.entries.push(public_entry(
            &id,
            &[PUB_HOST, PUB_OTHER],
            &[up.port()],
            true,
        ));
        for h in [PUB_HOST, PUB_OTHER] {
            fx.resolver.set(h, &[local()]);
        }
        let port = up.port();
        let rules = json!({"allow": [{"methods": ["GET"], "path": "/**"}]});
        let plain = scoped_claim(json!([host_target(PUB_HOST, port)]));
        let ruled = scoped_claim(json!([with_rules(
            host_target(PUB_HOST, port),
            rules.clone()
        )]));
        let flagged = scoped_claim(json!([{
            "host": PUB_HOST, "ports": [port], "requests": rules, "connect": true
        }]));
        let tokens: Vec<String> = [&plain, &ruled, &flagged]
            .iter()
            .map(|c| fx.mint_scoped("job-1", "user:alice", &[&id], c))
            .collect();
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let authority = format!("{PUB_HOST}:{port}");
        for (what, token) in [("no rules", &tokens[0]), ("connect flag", &tokens[2])] {
            let mut reply = connect_via(w, &authority, &[(TOKEN, token)])
                .await
                .expect("connect");
            assert_eq!(reply.status, 200, "{what}");
            echo(&mut reply.stream).await;
        }
        let basic = basic_proxy_auth("anything", &tokens[0]);
        let mut reply = connect_via(w, &authority, &[("proxy-authorization", &basic)])
            .await
            .expect("connect");
        assert_eq!(reply.status, 200, "basic credentials");
        echo(&mut reply.stream).await;

        let reply = connect_via(w, &authority, &[(TOKEN, &tokens[1])])
            .await
            .expect("connect");
        assert_eq!(reply.status, 403, "rules without the flag");
        super::connect::assert_empty_body(reply, "rules without the flag").await;
        let line = connect_refusal_line(&handle, &ruled, "rules without the flag").await;
        assert!(line.contains("reason=out_of_scope"), "{line}");
        assert!(line.ends_with(&scope_tail(&ruled)), "{line}");

        let other = format!("{PUB_OTHER}:{port}");
        let reply = connect_via(w, &other, &[(TOKEN, &tokens[0])])
            .await
            .expect("connect");
        assert_eq!(reply.status, 403, "name outside the scope");
        super::connect::assert_empty_body(reply, "name outside the scope").await;
        assert_eq!(up.hits(), 3, "a refused CONNECT was dialled");
    }
    .boxed()
}

/// A tcp entry's literal address is admitted by a `cidr` target containing it and refused outside it; a name is
/// admitted by a name target, with the resolved address checked against the entry's own policy.
fn scope_tcp_connect_literal_and_name(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scope_tcp_connect_literal_and_name";
        let up = spawn_tcp_echo().await;
        let mut fx = Fixtures::new();
        let id = format!("tcp-{}", slug(name));
        let ip = local_ip();
        let cidr = format!("{ip}/32");
        fx.entries.push(tcp_entry(
            &id,
            &["named.tcp.test"],
            &[cidr.as_str()],
            &[up.port()],
        ));
        fx.resolver.set("named.tcp.test", &[local()]);
        let port = up.port();
        let inside = scoped_claim(json!([{"cidr": cidr, "ports": [port]}]));
        let outside = scoped_claim(json!([{"cidr": "198.51.100.0/24", "ports": [port]}]));
        let by_name = scoped_claim(json!([host_target("named.tcp.test", port)]));
        let tokens: Vec<String> = [&inside, &outside, &by_name]
            .iter()
            .map(|c| fx.mint_scoped("job-1", "user:alice", &[&id], c))
            .collect();
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let literal = format!("{ip}:{port}");
        let named = format!("named.tcp.test:{port}");
        for (what, authority, token) in [
            ("literal inside", &literal, &tokens[0]),
            ("name in scope", &named, &tokens[2]),
        ] {
            let mut reply = connect_via(w, authority, &[(TOKEN, token)])
                .await
                .expect("connect");
            assert_eq!(reply.status, 200, "{what}");
            echo(&mut reply.stream).await;
        }
        let reply = connect_via(w, &literal, &[(TOKEN, &tokens[1])])
            .await
            .expect("connect");
        assert_eq!(reply.status, 403, "literal outside");
        super::connect::assert_empty_body(reply, "literal outside").await;
        let line = connect_refusal_line(&handle, &outside, "literal outside").await;
        assert!(line.contains("reason=out_of_scope"), "{line}");
        let reply = connect_via(w, &named, &[(TOKEN, &tokens[1])])
            .await
            .expect("connect");
        assert_eq!(reply.status, 403, "name outside");
        super::connect::assert_empty_body(reply, "name outside").await;
        assert_eq!(up.hits(), 2, "a refused CONNECT was dialled");
    }
    .boxed()
}

// ------------------------------------------------------------------------------------------------ WebSocket

/// A WebSocket handshake is decided like a request: the scope's rules read the path after the entry, a refusal is a
/// 403 with the fixed body before any dial, and a name outside the scope is out of scope.
fn scope_websocket_handshake_is_path_matched(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scope_websocket_handshake_is_path_matched";
        let up = spawn_ws_echo(None).await;
        let mut fx = Fixtures::new();
        fx.secrets.put_file("up-secret", "token", "s3cret-ws");
        let id = format!("ws-{}", slug(name));
        let other_id = format!("wsother-{}", slug(name));
        for (entry_id, host) in [(&id, NAME), (&other_id, OTHER)] {
            let mut e = ws_entry(entry_id, &up, Some("up-secret"));
            e.destination = Destination::Host {
                host: host.to_string(),
                port: up.port(),
            };
            fx.entries.push(e);
            fx.resolver.set(host, &[local()]);
        }
        let rules = json!({"allow": [{"methods": ["GET"], "path": "/chat"}]});
        let claim = scoped_claim(json!([with_rules(host_target(NAME, up.port()), rules)]));
        let token = fx.mint_scoped("job-1", "user:alice", &[&id, &other_id], &claim);
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let (resp, stream) = ws_handshake(w, &format!("/{id}/chat"), &[(TOKEN, &token)])
            .await
            .expect("handshake");
        assert_eq!(resp.status, 101, "in scope: {}", resp.text());
        let mut stream = stream.expect("stream");
        assert_eq!(ws_echo_roundtrip(&mut stream, "hi").await.unwrap(), "hi");
        let hits = up.hits();
        for (what, entry_id, target, body, reason, tail) in [
            (
                "path outside the rules",
                &id,
                format!("/{id}/other"),
                SCOPE_BODY,
                "path_not_allowed",
                rule_tail(&claim, "GET", "allow-miss"),
            ),
            (
                "name outside the scope",
                &other_id,
                format!("/{other_id}/chat"),
                OUT_BODY,
                "out_of_scope",
                scope_tail(&claim),
            ),
        ] {
            let (resp, stream) = ws_handshake(w, &target, &[(TOKEN, &token)])
                .await
                .expect("handshake");
            assert!(stream.is_none(), "{what}: upgraded");
            assert_eq!((resp.status, resp.text().as_str()), (403, body), "{what}");
            assert_audit_refusal(&handle, entry_id, reason, &tail, what).await;
        }
        assert_eq!(up.hits(), hits, "a refused handshake reached the upstream");
    }
    .boxed()
}

// ------------------------------------------------------------------------------------------------ dynamic

/// A dynamic service: the descriptor's host and port are checked against the scope before the secret is read, and the
/// rules read the path as forwarded. The in-scope request is the scoped one-shot client's real TLS dial.
fn scope_dynamic_service_outside_refused(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = super::dynamic::setup(Reply::Ok, ServicePosition::Bearer, "").await;
        let port = s.up.port();
        let outside_host = "other.acme.test";
        let outside = descriptor(
            s.owner,
            Uuid::new_v4(),
            outside_host,
            port,
            ServicePosition::Bearer,
        );
        s.fx.secrets.put_managed(
            managed_locator(s.owner, outside.id),
            "sk-outside",
            Some(kubeclaw_broker::HostBinding {
                host: outside_host.to_string(),
                port,
            }),
        );
        s.fx.resolver.set(outside_host, &[local()]);
        let descs = [s.desc.clone(), outside.clone()];
        let plain = scoped_claim(json!([host_target(super::dynamic::HOST, port)]));
        let ruled = scoped_claim(json!([with_rules(
            host_target(super::dynamic::HOST, port),
            api_rules()
        )]));
        let t_plain = s.fx.user_token_scoped(s.owner, &descs, "turn-1", &plain);
        let t_ruled = s.fx.user_token_scoped(s.owner, &descs, "turn-1", &ruled);
        let secrets = s.fx.secrets.clone();
        let handle = plane.start(s.fx).await.expect("plane starts");
        let at = |svc: Uuid, tail: &str| RawReq::get(&format!("/s/{svc}{tail}"));
        allowed(&handle, at(s.svc, "/v1/x").token(&t_plain), "in scope").await;
        assert_eq!(s.up.seen()[0].target, "/v1/x");
        let reads = secrets.reads();
        refused(
            &handle,
            &format!("svc:{}", outside.id),
            at(outside.id, "/v1/x").token(&t_plain),
            OUT_BODY,
            "out_of_scope",
            &dynamic_tail(&scope_tail(&plain)),
            "service outside the scope",
        )
        .await;
        assert_eq!(secrets.reads(), reads, "a refusal read a secret");
        let entry = format!("svc:{}", s.svc);
        allowed(
            &handle,
            at(s.svc, "/v1/items").token(&t_ruled),
            "rules allow",
        )
        .await;
        for (what, path, rule) in [
            ("deny rule", "/v1/admin/x", "deny:0"),
            ("allow miss", "/other", "allow-miss"),
        ] {
            refused(
                &handle,
                &entry,
                at(s.svc, path).token(&t_ruled),
                SCOPE_BODY,
                "path_not_allowed",
                &dynamic_tail(&rule_tail(&ruled, "GET", rule)),
                what,
            )
            .await;
        }
        assert_eq!(s.up.hits(), 2, "a refused request was dialled");
    }
    .boxed()
}

// ------------------------------------------------------------------------------------------------ the catalog

/// One `Host` entry with catalog rules, an unscoped token for it and its upstream.
async fn catalog_setup(case: &str, rules: Value) -> (Static, String) {
    let s = static_setup(case, Some(rules)).await;
    let token = s.fx.token("job-1", "user:alice", &[&s.id]);
    (s, token)
}

/// A `deny` list alone allows everything it does not match; an `allow` list alone refuses everything it does not match.
/// The refusal is the catalog layer's, and the unscoped line carries no scope root.
fn catalog_rules_allow_deny_and_default(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "catalog_rules_allow_deny_and_default";
        let (mut s, deny_token) = catalog_setup(
            name,
            json!({"deny": [{"methods": ["*"], "path": "/admin/**"}]}),
        )
        .await;
        let allow_id = format!("allow-{}", slug(name));
        s.fx.entries.push(named_entry(
            &allow_id,
            NAME,
            &s.up,
            Some(json!({"allow": [{"methods": ["GET"], "path": "/v1/*"}]})),
        ));
        let allow_token = s.fx.token("job-1", "user:alice", &[&allow_id]);
        let handle = plane.start(s.fx).await.expect("plane starts");
        allowed(
            &handle,
            get(&s.id, "/anything", &deny_token),
            "default allows",
        )
        .await;
        refused(
            &handle,
            &s.id,
            get(&s.id, "/admin/users", &deny_token),
            CATALOG_BODY,
            "path_not_allowed",
            &catalog_tail("GET", "deny:0"),
            "deny rule",
        )
        .await;
        allowed(
            &handle,
            get(&allow_id, "/v1/items", &allow_token),
            "allow list",
        )
        .await;
        refused(
            &handle,
            &allow_id,
            get(&allow_id, "/v2/items", &allow_token),
            CATALOG_BODY,
            "path_not_allowed",
            &catalog_tail("GET", "allow-miss"),
            "allow miss",
        )
        .await;
        for id in [&s.id, &allow_id] {
            assert!(
                handle
                    .obs
                    .audit_lines(id)
                    .iter()
                    .filter(|l| l.contains("reason=path_not_allowed"))
                    .all(|l| !l.contains("scope_root")),
                "an unscoped refusal carries a scope root"
            );
        }
        assert_eq!(s.up.hits(), 2);
    }
    .boxed()
}

/// A request both an allow rule and a deny rule match is refused.
fn catalog_rules_deny_wins(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let (s, token) = catalog_setup(
            "catalog_rules_deny_wins",
            json!({
                "allow": [{"methods": ["GET"], "path": "/v1/**"}],
                "deny": [{"methods": ["GET"], "path": "/v1/secret"}]
            }),
        )
        .await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        allowed(&handle, get(&s.id, "/v1/ok", &token), "allowed").await;
        refused(
            &handle,
            &s.id,
            get(&s.id, "/v1/secret", &token),
            CATALOG_BODY,
            "path_not_allowed",
            &catalog_tail("GET", "deny:0"),
            "deny wins",
        )
        .await;
        assert_eq!(s.up.hits(), 1);
    }
    .boxed()
}

/// When any rule applies, a request whose raw path would read differently to the rule and to the upstream is refused
/// before either: on the catalog's layer for a catalog rule, on the scope's for a scope rule.
async fn hygiene_refusals(
    plane: &dyn DataPlane,
    case: &str,
    paths: &[&str],
    kind: &str,
    traversal: &[&str],
) {
    let (mut s, cat_token) =
        catalog_setup(case, json!({"allow": [{"methods": ["*"], "path": "/**"}]})).await;
    let scoped_id = format!("sco-{}", slug(case));
    s.fx.entries
        .push(named_entry(&scoped_id, NAME, &s.up, None));
    let claim = scoped_claim(json!([with_rules(
        host_target(NAME, s.up.port()),
        json!({"allow": [{"methods": ["*"], "path": "/**"}]})
    )]));
    let sco_token =
        s.fx.mint_scoped("job-1", "user:alice", &[&scoped_id], &claim);
    let handle = plane.start(s.fx).await.expect("plane starts");
    allowed(&handle, get(&s.id, "/v1/x", &cat_token), "catalog control").await;
    allowed(
        &handle,
        get(&scoped_id, "/v1/x", &sco_token),
        "scope control",
    )
    .await;
    let rule = format!("hygiene:{kind}");
    for path in paths {
        refused(
            &handle,
            &s.id,
            get(&s.id, path, &cat_token),
            CATALOG_BODY,
            "path_not_allowed",
            &catalog_tail("GET", &rule),
            &format!("catalog {path}"),
        )
        .await;
        refused(
            &handle,
            &scoped_id,
            get(&scoped_id, path, &sco_token),
            SCOPE_BODY,
            "path_not_allowed",
            &rule_tail(&claim, "GET", &rule),
            &format!("scope {path}"),
        )
        .await;
    }
    // A path that decodes to a `..` segment is refused earlier still, by the traversal check every route runs first.
    for path in traversal {
        for (id, token) in [(&s.id, &cat_token), (&scoped_id, &sco_token)] {
            let resp = status_of(&handle, get(id, path, token)).await;
            assert_eq!(resp.status, 400, "traversal {path}: {}", resp.text());
            assert_eq!(resp.text(), "path traversal is not allowed", "{path}");
        }
    }
    assert_eq!(s.up.hits(), 2, "a refused path was dialled");
}

fn encoded_slash_refused(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        hygiene_refusals(
            plane,
            "encoded_slash_refused",
            &["/v1%2Fadmin", "/v1%2fadmin", "/v1%5Cadmin", "/v1%5cadmin"],
            "encoded_separator",
            &[],
        )
        .await
    }
    .boxed()
}

fn encoded_dot_refused(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        hygiene_refusals(
            plane,
            "encoded_dot_refused",
            &["/v1/a%2eb", "/v1/%2E/x", "/v1/a%00b"],
            "encoded_separator",
            &["/v1/%2e%2e/x"],
        )
        .await
    }
    .boxed()
}

fn percent_25_refused(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        hygiene_refusals(
            plane,
            "percent_25_refused",
            &["/v1/%252f", "/v1/100%25"],
            "encoded_separator",
            &[],
        )
        .await
    }
    .boxed()
}

fn backslash_and_double_slash_refused(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        hygiene_refusals(
            plane,
            "backslash_and_double_slash_refused_bs",
            &["/v1\\admin"],
            "backslash",
            &[],
        )
        .await;
        hygiene_refusals(
            plane,
            "backslash_and_double_slash_refused_ds",
            &["/v1//admin"],
            "empty_segment",
            &[],
        )
        .await;
    }
    .boxed()
}

/// A trailing slash is a different path: `/v1/items` is allowed and `/v1/items/` is not.
fn trailing_slash_is_a_different_path(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let (s, token) = catalog_setup(
            "trailing_slash_is_a_different_path",
            json!({"allow": [{"methods": ["GET"], "path": "/v1/items"}]}),
        )
        .await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        allowed(&handle, get(&s.id, "/v1/items", &token), "no slash").await;
        refused(
            &handle,
            &s.id,
            get(&s.id, "/v1/items/", &token),
            CATALOG_BODY,
            "path_not_allowed",
            &catalog_tail("GET", "allow-miss"),
            "trailing slash",
        )
        .await;
        assert_eq!(s.up.hits(), 1);
    }
    .boxed()
}

/// Methods are exact: `HEAD` is not `GET`, and a method no rule lists is refused.
fn method_mismatch_refused(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let (s, token) = catalog_setup(
            "method_mismatch_refused",
            json!({"allow": [{"methods": ["GET"], "path": "/v1/**"}]}),
        )
        .await;
        let handle = plane.start(s.fx).await.expect("plane starts");
        allowed(&handle, get(&s.id, "/v1/items", &token), "GET").await;
        for method in ["POST", "HEAD", "DELETE"] {
            refused(
                &handle,
                &s.id,
                get(&s.id, "/v1/items", &token).method(method),
                CATALOG_BODY,
                "path_not_allowed",
                &catalog_tail(method, "allow-miss"),
                method,
            )
            .await;
        }
        assert_eq!(s.up.hits(), 1);
    }
    .boxed()
}

/// When rules apply, the method-override headers never reach the upstream; without rules the request is untouched.
fn method_override_header_removed(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "method_override_header_removed";
        let (mut s, token) = catalog_setup(
            name,
            json!({"allow": [{"methods": ["GET"], "path": "/**"}]}),
        )
        .await;
        let plain_id = format!("plain-{}", slug(name));
        s.fx.entries.push(named_entry(&plain_id, NAME, &s.up, None));
        let plain_token = s.fx.token("job-1", "user:alice", &[&plain_id]);
        let handle = plane.start(s.fx).await.expect("plane starts");
        let overrides = [
            ("x-http-method-override", "DELETE"),
            ("x-http-method", "DELETE"),
            ("x-method-override", "DELETE"),
        ];
        let mut req = get(&s.id, "/v1/x", &token);
        for (k, v) in overrides {
            req = req.header(k, v);
        }
        allowed(&handle, req, "rules apply").await;
        let names = seen_header_names(&s.up);
        for (k, _) in overrides {
            assert!(
                !names.iter().any(|n| n == k),
                "{k} reached the upstream: {names:?}"
            );
        }
        let before = s.up.seen().len();
        let mut req = get(&plain_id, "/v1/x", &plain_token);
        for (k, v) in overrides {
            req = req.header(k, v);
        }
        allowed(&handle, req, "no rules").await;
        let seen = s.up.seen();
        let names: Vec<&str> = seen[before..]
            .iter()
            .flat_map(|x| x.headers.iter().map(|(k, _)| k.as_str()))
            .collect();
        for (k, _) in overrides {
            assert!(
                names.contains(&k),
                "{k} was removed without rules: {names:?}"
            );
        }
    }
    .boxed()
}

// ------------------------------------------------------------------------------------------------ bodies, lines

/// Every refusal of the feature is a 403 with one of the three fixed bodies and `content-length` of its text.
fn refusal_is_403_with_the_fixed_body(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "refusal_is_403_with_the_fixed_body";
        let (mut s, cat_token) = catalog_setup(
            name,
            json!({"deny": [{"methods": ["*"], "path": "/admin"}]}),
        )
        .await;
        let scoped_id = format!("sco-{}", slug(name));
        s.fx.entries
            .push(named_entry(&scoped_id, NAME, &s.up, None));
        let claim = scoped_claim(json!([with_rules(
            host_target(NAME, s.up.port()),
            json!({"deny": [{"methods": ["*"], "path": "/admin"}]})
        )]));
        let out = scoped_claim(json!([host_target(OTHER, s.up.port())]));
        let sco_token =
            s.fx.mint_scoped("job-1", "user:alice", &[&scoped_id], &claim);
        let out_token = s.fx.mint_scoped("job-1", "user:alice", &[&scoped_id], &out);
        let handle = plane.start(s.fx).await.expect("plane starts");
        for (what, req, body) in [
            ("catalog", get(&s.id, "/admin", &cat_token), CATALOG_BODY),
            ("scope", get(&scoped_id, "/admin", &sco_token), SCOPE_BODY),
            ("out of scope", get(&scoped_id, "/x", &out_token), OUT_BODY),
        ] {
            let resp = status_of(&handle, req).await;
            assert_eq!(resp.status, 403, "{what}");
            assert_eq!(resp.text(), body, "{what}");
            assert_eq!(
                resp.header("content-length"),
                Some(body.len().to_string().as_str()),
                "{what}: {:?}",
                resp.headers
            );
        }
        assert_eq!(s.up.hits(), 0);
    }
    .boxed()
}

/// Neither the path nor the query of a refused request reaches an audit line or an event.
fn query_is_never_in_the_audit_line(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "query_is_never_in_the_audit_line";
        let (mut s, cat_token) = catalog_setup(
            name,
            json!({"allow": [{"methods": ["GET"], "path": "/v1/ok"}]}),
        )
        .await;
        let other_id = format!("other-{}", slug(name));
        s.fx.entries
            .push(named_entry(&other_id, OTHER, &s.up, None));
        let claim = scoped_claim(json!([host_target(NAME, s.up.port())]));
        let sco_token =
            s.fx.mint_scoped("job-1", "user:alice", &[&other_id], &claim);
        let handle = plane.start(s.fx).await.expect("plane starts");
        let (path_marker, query_marker) = ("PATHMARK-dq7", "QUERYMARK-dq7");
        let target = format!("/v1/{path_marker}?k={query_marker}");
        refused(
            &handle,
            &s.id,
            get(&s.id, &target, &cat_token),
            CATALOG_BODY,
            "path_not_allowed",
            &catalog_tail("GET", "allow-miss"),
            "catalog",
        )
        .await;
        refused(
            &handle,
            &other_id,
            get(&other_id, &target, &sco_token),
            OUT_BODY,
            "out_of_scope",
            &scope_tail(&claim),
            "scope",
        )
        .await;
        let text = handle.obs.log_text();
        for marker in [path_marker, query_marker] {
            assert!(
                !text.contains(marker),
                "{marker} reached a log line or an event"
            );
        }
    }
    .boxed()
}

/// A scoped token never opens a tunnel: the tunnel route accepts only its own token type.
fn scoped_token_refused_by_the_tunnel_route(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scoped_token_refused_by_the_tunnel_route";
        let up = spawn_tcp_echo().await;
        let mut fx = Fixtures::new();
        let id = format!("tun-{}", slug(name));
        fx.entries.push(tunnel_entry(&id, "tun.test", up.port()));
        fx.resolver.set("tun.test", &[local()]);
        let claim = scoped_claim(json!([host_target("tun.test", up.port())]));
        let scoped = fx.mint_scoped("job-1", "user:alice", &[&id], &claim);
        let good = fx.tunnel_token("job-1", "user:alice", &[&id]);
        let handle = plane.start(fx).await.expect("plane starts");
        let authority = format!("tun.test:{}", up.port());
        let mut reply = connect_via(handle.workload, &authority, &[(TOKEN, &good)])
            .await
            .expect("connect");
        assert_eq!(reply.status, 200, "tunnel token");
        echo(&mut reply.stream).await;
        let reply = connect_via(handle.workload, &authority, &[(TOKEN, &scoped)])
            .await
            .expect("connect");
        assert_eq!(reply.status, 403, "scoped token");
        super::connect::assert_empty_body(reply, "scoped token").await;
        assert_eq!(up.hits(), 1, "a scoped token opened a tunnel");
    }
    .boxed()
}

/// An unscoped token decides and logs as before: no scope root on any line, no rule fields, and a refusal of the
/// entry's own policy keeps its old reason.
fn unscoped_token_unchanged(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "unscoped_token_unchanged";
        let s = static_setup(name, None).await;
        let token = s.fx.token("job-1", "user:alice", &[&s.id]);
        let handle = plane.start(s.fx).await.expect("plane starts");
        allowed(&handle, get(&s.id, "/v1/x?q=1", &token), "unscoped").await;
        let line = wait_audit(handle.obs.as_ref(), &s.id, "decision=allowed")
            .await
            .expect("the allowed line");
        assert!(line.ends_with("decision=allowed reason=-"), "{line}");
        assert!(!line.contains("scope_root"), "{line}");
        let lines = handle.obs.audit_lines(&s.id);
        assert_eq!(lines.len(), 1, "{lines:#?}");
    }
    .boxed()
}

// ------------------------------------------------------------------------------------------------ ports, hygiene

/// One open public entry for `api.pub.test` in front of a TLS upstream, and the upstream.
async fn public_rig(case: &str) -> (Fixtures, String, Upstream) {
    let pki = Pki::new(&[PUB_HOST], &[]);
    let up = spawn_tls(Reply::Ok, &pki).await;
    let mut fx = Fixtures::new();
    fx.ca_pem = Some(pki.ca_pem.clone());
    fx.resolver.set(PUB_HOST, &[local()]);
    let id = format!("pub-{}", slug(case));
    fx.entries
        .push(public_entry(&id, &[PUB_HOST], &[up.port()], true));
    (fx, id, up)
}

/// A port outside the target's `ports` is out of scope on the public path form.
fn scope_port_refused_public_path(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let (fx, id, up) = public_rig("scope_port_refused_public_path").await;
        let port = up.port();
        let ok = scoped_claim(json!([host_target(PUB_HOST, port)]));
        let wrong = scoped_claim(json!([host_target(PUB_HOST, closed_neighbour(port))]));
        let (t_ok, t_wrong) = (
            fx.mint_scoped("job-1", "user:alice", &[&id], &ok),
            fx.mint_scoped("job-1", "user:alice", &[&id], &wrong),
        );
        let handle = plane.start(fx).await.expect("plane starts");
        let path = format!("/{PUB_HOST}:{port}/v1/ping");
        allowed(&handle, get(&id, &path, &t_ok), "listed port").await;
        refused(
            &handle,
            &id,
            get(&id, &path, &t_wrong),
            OUT_BODY,
            "out_of_scope",
            &scope_tail(&wrong),
            "unlisted port",
        )
        .await;
        assert_eq!(up.hits(), 1, "an out-of-scope port was dialled");
    }
    .boxed()
}

/// A port outside the target's `ports` is out of scope for a dynamic service.
fn scope_port_refused_dynamic(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = super::dynamic::setup(Reply::Ok, ServicePosition::Bearer, "").await;
        let port = s.up.port();
        let ok = scoped_claim(json!([host_target(super::dynamic::HOST, port)]));
        let wrong = scoped_claim(json!([host_target(
            super::dynamic::HOST,
            closed_neighbour(port)
        )]));
        let descs = [s.desc.clone()];
        let t_ok = s.fx.user_token_scoped(s.owner, &descs, "turn-1", &ok);
        let t_wrong = s.fx.user_token_scoped(s.owner, &descs, "turn-1", &wrong);
        let handle = plane.start(s.fx).await.expect("plane starts");
        let at = |t: &str| RawReq::get(&format!("/s/{}/v1/x", s.svc)).token(t);
        allowed(&handle, at(&t_ok), "listed port").await;
        refused(
            &handle,
            &format!("svc:{}", s.svc),
            at(&t_wrong),
            OUT_BODY,
            "out_of_scope",
            &dynamic_tail(&scope_tail(&wrong)),
            "unlisted port",
        )
        .await;
        assert_eq!(s.up.hits(), 1, "an out-of-scope port was dialled");
    }
    .boxed()
}

/// A port outside the target's `ports` is out of scope for a public CONNECT (an empty 403).
fn scope_port_refused_connect(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "scope_port_refused_connect";
        let up = spawn_tcp_echo().await;
        let mut fx = Fixtures::new();
        let id = format!("pub-{}", slug(name));
        fx.entries
            .push(public_entry(&id, &[PUB_HOST], &[up.port()], true));
        fx.resolver.set(PUB_HOST, &[local()]);
        let port = up.port();
        let ok = scoped_claim(json!([host_target(PUB_HOST, port)]));
        let wrong = scoped_claim(json!([host_target(PUB_HOST, closed_neighbour(port))]));
        let (t_ok, t_wrong) = (
            fx.mint_scoped("job-1", "user:alice", &[&id], &ok),
            fx.mint_scoped("job-1", "user:alice", &[&id], &wrong),
        );
        let handle = plane.start(fx).await.expect("plane starts");
        let authority = format!("{PUB_HOST}:{port}");
        let mut reply = connect_via(handle.workload, &authority, &[(TOKEN, &t_ok)])
            .await
            .expect("connect");
        assert_eq!(reply.status, 200, "listed port");
        echo(&mut reply.stream).await;
        let reply = connect_via(handle.workload, &authority, &[(TOKEN, &t_wrong)])
            .await
            .expect("connect");
        assert_eq!(reply.status, 403, "unlisted port");
        super::connect::assert_empty_body(reply, "unlisted port").await;
        let line = connect_refusal_line(&handle, &wrong, "unlisted port").await;
        assert!(line.contains("reason=out_of_scope"), "{line}");
        assert_eq!(up.hits(), 1, "an out-of-scope port was dialled");
    }
    .boxed()
}

fn allow_all() -> Value {
    json!({"allow": [{"methods": ["*"], "path": "/**"}]})
}

/// A path the rule and the upstream could read differently is refused before the rule runs, on a WebSocket handshake.
fn hygiene_refused_on_websocket(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "hygiene_refused_on_websocket";
        let up = spawn_ws_echo(None).await;
        let mut fx = Fixtures::new();
        fx.secrets.put_file("up-secret", "token", "s3cret-ws");
        let id = format!("ws-{}", slug(name));
        let mut e = ws_entry(&id, &up, Some("up-secret"));
        e.destination = Destination::Host {
            host: NAME.to_string(),
            port: up.port(),
        };
        fx.entries.push(e);
        fx.resolver.set(NAME, &[local()]);
        let claim = scoped_claim(json!([with_rules(
            host_target(NAME, up.port()),
            allow_all()
        )]));
        let token = fx.mint_scoped("job-1", "user:alice", &[&id], &claim);
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let (resp, stream) = ws_handshake(w, &format!("/{id}/chat"), &[(TOKEN, &token)])
            .await
            .expect("handshake");
        assert_eq!(resp.status, 101, "control: {}", resp.text());
        drop(stream);
        let hits = up.hits();
        for (path, kind) in [
            ("/chat%2Fx", "encoded_separator"),
            ("/chat%5cx", "encoded_separator"),
            ("/chat\\x", "backslash"),
            ("/chat//x", "empty_segment"),
        ] {
            let (resp, stream) = ws_handshake(w, &format!("/{id}{path}"), &[(TOKEN, &token)])
                .await
                .expect("handshake");
            assert!(stream.is_none(), "{path}: upgraded");
            assert_eq!(
                (resp.status, resp.text().as_str()),
                (403, SCOPE_BODY),
                "{path}"
            );
            let rule = format!("hygiene:{kind}");
            assert_audit_refusal(
                &handle,
                &id,
                "path_not_allowed",
                &rule_tail(&claim, "GET", &rule),
                path,
            )
            .await;
        }
        assert_eq!(up.hits(), hits, "a refused handshake reached the upstream");
    }
    .boxed()
}

/// The same hygiene refusals on the public path form.
fn hygiene_refused_on_public_path(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let (fx, id, up) = public_rig("hygiene_refused_on_public_path").await;
        let port = up.port();
        let claim = scoped_claim(json!([with_rules(
            host_target(PUB_HOST, port),
            allow_all()
        )]));
        let token = fx.mint_scoped("job-1", "user:alice", &[&id], &claim);
        let handle = plane.start(fx).await.expect("plane starts");
        let at = |tail: &str| format!("/{PUB_HOST}:{port}{tail}");
        allowed(&handle, get(&id, &at("/v1/x"), &token), "control").await;
        for (path, kind) in [
            ("/v1%2Fadmin", "encoded_separator"),
            ("/v1%252f", "encoded_separator"),
            ("/v1//admin", "empty_segment"),
        ] {
            refused(
                &handle,
                &id,
                get(&id, &at(path), &token),
                SCOPE_BODY,
                "path_not_allowed",
                &rule_tail(&claim, "GET", &format!("hygiene:{kind}")),
                path,
            )
            .await;
        }
        assert_eq!(up.hits(), 1, "a refused path was dialled");
    }
    .boxed()
}

/// The same hygiene refusals on a dynamic service, before the secret is read.
fn hygiene_refused_on_dynamic(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let s = super::dynamic::setup(Reply::Ok, ServicePosition::Bearer, "").await;
        let port = s.up.port();
        let claim = scoped_claim(json!([with_rules(
            host_target(super::dynamic::HOST, port),
            allow_all()
        )]));
        let token =
            s.fx.user_token_scoped(s.owner, std::slice::from_ref(&s.desc), "turn-1", &claim);
        let secrets = s.fx.secrets.clone();
        let handle = plane.start(s.fx).await.expect("plane starts");
        let at = |tail: &str| RawReq::get(&format!("/s/{}{tail}", s.svc)).token(&token);
        allowed(&handle, at("/v1/x"), "control").await;
        let reads = secrets.reads();
        for (path, kind) in [
            ("/v1%2Fadmin", "encoded_separator"),
            ("/v1//admin", "empty_segment"),
        ] {
            refused(
                &handle,
                &format!("svc:{}", s.svc),
                at(path),
                SCOPE_BODY,
                "path_not_allowed",
                &dynamic_tail(&rule_tail(&claim, "GET", &format!("hygiene:{kind}"))),
                path,
            )
            .await;
        }
        assert_eq!(secrets.reads(), reads, "a refusal read a secret");
        assert_eq!(s.up.hits(), 1, "a refused path was dialled");
    }
    .boxed()
}
