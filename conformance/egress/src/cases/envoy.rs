//! Envoy-only cases (spec 6.4, 7): the security properties of the static Envoy config and of the bytes Envoy keeps,
//! and the pins of what its codec answers differently from the Rust plane. Each runs only on the `envoy` plane
//! (`Scope::Only`) and each has a positive control, so a pass is never vacuous.

use std::net::SocketAddr;

use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use kubeclaw_broker::{CredentialPosition, Destination, ServicePosition};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::client::{connect_via, send, send_raw, RawReq};
use crate::contract::DEST_NOT_ALLOWED;
use crate::fixtures::{host_entry, local_ip, slug, tunnel_entry, Fixtures, Pki};
use crate::plane::{wait_audit, wait_event_matching, wait_events, DataPlane, Observe, WAIT};
use crate::runner::{Area, Case, Scope};
use crate::upstream::{spawn_http, spawn_tcp_echo, spawn_tls, Reply};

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
    vec![
        case!(envoy_client_routing_headers_ignored),
        case!(envoy_tls_san_mismatch_per_name_on_a_shared_ip),
        case!(envoy_resolver_runs_before_any_dial),
        case!(envoy_stats_listener_exposes_only_prometheus),
        case!(envoy_no_stamped_credential_in_logs_or_access_log_wire),
        case!(envoy_query_stamped_value_absent_from_access_log_wire),
        case!(envoy_codec_answers_are_pinned),
        case!(envoy_unsupported_positions_are_refused_untouched),
    ]
}

const TOKEN: &str = "x-kubeclaw-token";

fn set_host(e: &mut kubeclaw_broker::CatalogEntry, host: &str, port: u16) {
    e.destination = Destination::Host {
        host: host.to_string(),
        port,
    };
}

/// The decoy a smuggled routing header would point at, and the proof the decoy counts hits at all.
async fn decoy() -> (crate::upstream::Upstream, String) {
    let d = spawn_http(Reply::Status(418, "decoy")).await;
    let addr = d.addr.to_string();
    let control = send(d.addr, RawReq::get("/control")).await.expect("decoy");
    assert_eq!(control.status, 418, "the decoy answers");
    assert_eq!(
        d.hits(),
        1,
        "positive control: the decoy counts a direct hit"
    );
    (d, addr)
}

/// A client's `x-envoy-original-dst-host`, `x-kubeclaw-cluster` and `x-envoy-*` change no route: on a path route, every
/// control route (`/keys`, `/keys.jwks`, `/healthz`, `/verify/x`) and a CONNECT, the decoy upstream records no hit.
fn envoy_client_routing_headers_ignored(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "envoy_client_routing_headers_ignored";
        let (decoy, decoy_addr) = decoy().await;
        let real = spawn_http(Reply::Ok).await;
        let echo = spawn_tcp_echo().await;
        let mut fx = Fixtures::new();
        fx.secrets.put_file("up-secret", "token", "s3cret-route");
        let id = format!("up-{}", slug(name));
        fx.entries.push(host_entry(
            &id,
            &real,
            Some("up-secret"),
            CredentialPosition::Header,
        ));
        let tun = format!("tun-{}", slug(name));
        fx.entries.push(tunnel_entry(&tun, "tun.test", echo.port()));
        fx.resolver
            .set("tun.test", &[std::net::IpAddr::V4(local_ip())]);
        let token = fx.token("job-1", "user:alice", &[&id]);
        let tun_token = fx.tunnel_token("job-1", "user:alice", &[&tun]);
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let smuggle = [
            ("x-envoy-original-dst-host", decoy_addr.as_str()),
            ("x-kubeclaw-cluster", "tcp"),
            ("x-envoy-foo", "1"),
        ];
        let mut path = RawReq::get(&format!("/{id}/x")).token(&token);
        for (k, v) in smuggle {
            path = path.header(k, v);
        }
        let r = send(w, path).await.expect("response");
        assert_eq!((r.status, r.text().as_str()), (200, "up-ok"), "path route");
        assert_eq!(real.hits(), 1);
        for target in ["/keys", "/keys.jwks", "/healthz", "/verify/x"] {
            let mut req = RawReq::get(target);
            for (k, v) in smuggle {
                req = req.header(k, v);
            }
            let r = send(w, req).await.expect("response");
            assert_ne!(r.status, 418, "{target} reached the decoy");
        }
        let auth = format!("tun.test:{}", echo.port());
        let mut headers = vec![(TOKEN, tun_token.as_str())];
        headers.extend(smuggle);
        let mut t = connect_via(w, &auth, &headers).await.expect("connect");
        assert_eq!(t.status, 200, "tunnel");
        t.stream.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        tokio::time::timeout(WAIT, t.stream.read_exact(&mut buf))
            .await
            .expect("echo")
            .expect("read");
        assert_eq!(&buf, b"ping");
        assert_eq!(echo.hits(), 1, "the tunnel reached the echo, not the decoy");
        assert_eq!(
            decoy.hits(),
            1,
            "only the positive control reached the decoy"
        );
    }
    .boxed()
}

/// The certificate is checked against the NAME the entry names, on a shared address: the upstream's certificate has
/// the SAN `a.test` only; `a.test` and `b.test` both resolve to it. `a` is 200, `b` is 502 with one `tls_failed`
/// event, and no request crossed the failed handshake.
fn envoy_tls_san_mismatch_per_name_on_a_shared_ip(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "envoy_tls_san_mismatch_per_name_on_a_shared_ip";
        let pki = Pki::new(&["a.test"], &[]);
        let up = spawn_tls(Reply::Ok, &pki).await;
        let mut fx = Fixtures::new();
        fx.ca_pem = Some(pki.ca_pem.clone());
        fx.secrets.put_file("up-secret", "token", "s3cret-san");
        let ip = std::net::IpAddr::V4(local_ip());
        let mut ids = Vec::new();
        for host in ["a.test", "b.test"] {
            let id = format!("{}-{}", slug(name), host.trim_end_matches(".test"));
            let mut e = host_entry(&id, &up, Some("up-secret"), CredentialPosition::Header);
            e.scheme = kubeclaw_broker::UpstreamScheme::Https;
            set_host(&mut e, host, up.port());
            fx.resolver.set(host, &[ip]);
            fx.entries.push(e);
            ids.push(id);
        }
        let token = fx.token("job-1", "user:alice", &[&ids[0], &ids[1]]);
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let ok = send(w, RawReq::get(&format!("/{}/x", ids[0])).token(&token))
            .await
            .expect("response");
        assert_eq!(ok.status, 200, "a.test: {}", ok.text());
        assert_eq!(
            up.hits(),
            1,
            "positive control: a.test reached the upstream"
        );
        let bad = send(w, RawReq::get(&format!("/{}/x", ids[1])).token(&token))
            .await
            .expect("response");
        assert_eq!(
            (bad.status, bad.text().as_str()),
            (502, "upstream request failed")
        );
        assert_eq!(up.hits(), 1, "a request crossed the failed handshake");
        let events = wait_events(handle.obs.as_ref(), &ids[1], 1).await;
        let failed: Vec<_> = events.iter().filter(|e| e.reason == "tls_failed").collect();
        assert_eq!(failed.len(), 1, "{events:?}");
        assert_eq!(failed[0].count, 1, "{events:?}");
    }
    .boxed()
}

/// The decision resolves and checks the name before Envoy is told any address: a name that resolves to a denied
/// address is a 403 after at least one lookup, and the upstream (listening on that very address) sees no connection.
fn envoy_resolver_runs_before_any_dial(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let name = "envoy_resolver_runs_before_any_dial";
        let up = spawn_http(Reply::Ok).await;
        let mut fx = Fixtures::new();
        fx.secrets.put_file("up-secret", "token", "s3cret-res");
        let allowed = format!("ok-{}", slug(name));
        let denied = format!("loop-{}", slug(name));
        let mut e = host_entry(&allowed, &up, Some("up-secret"), CredentialPosition::Header);
        set_host(&mut e, "good.test", up.port());
        fx.entries.push(e);
        let mut e = host_entry(&denied, &up, Some("up-secret"), CredentialPosition::Header);
        set_host(&mut e, "loop.test", up.port());
        fx.entries.push(e);
        fx.resolver
            .set("good.test", &[std::net::IpAddr::V4(local_ip())]);
        fx.resolver.set(
            "loop.test",
            &[std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)],
        );
        let resolver = fx.resolver.clone();
        let token = fx.token("job-1", "user:alice", &[&allowed, &denied]);
        let handle = plane.start(fx).await.expect("plane starts");
        let w = handle.workload;
        let ok = send(w, RawReq::get(&format!("/{allowed}/x")).token(&token))
            .await
            .expect("response");
        assert_eq!(ok.status, 200, "positive control: {}", ok.text());
        assert_eq!(up.hits(), 1);
        let r = send(w, RawReq::get(&format!("/{denied}/x")).token(&token))
            .await
            .expect("response");
        assert_eq!((r.status, r.text().as_str()), (403, DEST_NOT_ALLOWED));
        assert!(
            resolver.lookups("loop.test") >= 1,
            "the name was not resolved"
        );
        assert_eq!(up.hits(), 1, "the denied address was dialled");
    }
    .boxed()
}

async fn http_status(addr: SocketAddr, method: &str, target: &str) -> u16 {
    let raw = format!("{method} {target} HTTP/1.1\r\nhost: stats\r\nconnection: close\r\ncontent-length: 0\r\n\r\n");
    send_raw(addr, raw.as_bytes())
        .await
        .unwrap_or_else(|e| panic!("{method} {target}: {e}"))
        .status
}

/// The stats port serves `GET /stats/prometheus` and nothing else of the admin interface.
fn envoy_stats_listener_exposes_only_prometheus(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        let handle = plane.start(Fixtures::new()).await.expect("plane starts");
        let stats = handle.obs.aux_addr("stats").expect("the stats listener");
        assert_eq!(http_status(stats, "GET", "/stats/prometheus").await, 200);
        for target in [
            "/stats",
            "/stats?format=json",
            "/config_dump",
            "/quitquitquit",
            "/logging",
            "/healthcheck/fail",
            "/healthcheck/ok",
            "/server_info",
            "/clusters",
            "/",
        ] {
            assert_eq!(http_status(stats, "GET", target).await, 404, "GET {target}");
        }
        for target in [
            "/quitquitquit",
            "/healthcheck/fail",
            "/logging?level=trace",
            "/stats/prometheus",
        ] {
            assert_ne!(
                http_status(stats, "POST", target).await,
                200,
                "POST {target}"
            );
        }
        // Still serving after all of that.
        assert_eq!(http_status(stats, "GET", "/stats/prometheus").await, 200);
    }
    .boxed()
}

/// Every source a scan covers: the plane's log text and each access-log entry as its bytes. Returns the names of the
/// sources that contain any needle.
pub fn leaks(obs: &dyn Observe, needles: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    let log = obs.log_text();
    for n in needles {
        if log.contains(n) {
            found.push(format!("log text holds {} bytes of a needle", n.len()));
        }
    }
    for (i, entry) in obs.wire_entries().iter().enumerate() {
        for n in needles {
            if entry.windows(n.len()).any(|w| w == n.as_bytes()) {
                found.push(format!(
                    "access-log entry {i} holds a needle of {} bytes",
                    n.len()
                ));
            }
        }
    }
    found
}

/// An `Observe` whose log text is fixed: the positive control of the log scan.
struct Planted(String);

impl Observe for Planted {
    fn audit_lines(&self, _entry: &str) -> Vec<String> {
        Vec::new()
    }
    fn events(&self, _entry: &str) -> Vec<crate::plane::EgressEvent> {
        Vec::new()
    }
    fn metrics(&self) -> String {
        String::new()
    }
    fn log_text(&self) -> String {
        self.0.clone()
    }
}

/// The header-stamped secret, the query-stamped value and the token are in no log text; and the header secret and the
/// token are in no access-log entry that crossed to the decision service (the TLS failure included). The query value in
/// the entries is `envoy_query_stamped_value_absent_from_access_log_wire`. Control: the scan sees the request path
/// marker the entries do carry.
fn envoy_no_stamped_credential_in_logs_or_access_log_wire(
    plane: &dyn DataPlane,
) -> BoxFuture<'_, ()> {
    async move {
        let s = stamped_requests(
            "envoy_no_stamped_credential_in_logs_or_access_log_wire",
            plane,
        )
        .await;
        let obs = s.handle.obs.as_ref();
        assert!(
            leaks(obs, &[s.marker.as_str()])
                .iter()
                .any(|l| l.starts_with("access-log")),
            "positive control: the scan does not see the request path in the access-log entries"
        );
        let log = obs.log_text();
        assert!(
            !log.trim().is_empty(),
            "the log text is empty: the scan would see nothing"
        );
        // Positive control of the log scan: a secret planted in a log text is found by `leaks`.
        let planted = Planted(format!("{log}\nplanted {}", s.hdr_secret));
        assert!(
            leaks(&planted, &[s.hdr_secret])
                .iter()
                .any(|l| l.starts_with("log text")),
            "positive control: the scan does not find a secret planted in the log text"
        );
        for secret in [s.hdr_secret, s.query_secret, s.token.as_str()] {
            assert!(
                !log.contains(secret),
                "a {}-byte secret is in the log text",
                secret.len()
            );
        }
        let wire = leaks(obs, &[s.hdr_secret, s.token.as_str()]);
        assert!(wire.is_empty(), "{wire:?}");
    }
    .boxed()
}

/// Envoy writes the request path as it is when the stream ends into the access-log entry, and the ext_authz answer
/// replaced `:path` with the query-stamped one, so the stamped value crosses the loopback gRPC stream to the decision
/// service (which never logs or keeps it: `als_tests`). Envoy has no setting to leave the path out. The Rust plane has no
/// such stream, so the requirement (no entry holds the value) is the spec's and this plane does not meet it.
fn envoy_query_stamped_value_absent_from_access_log_wire(
    plane: &dyn DataPlane,
) -> BoxFuture<'_, ()> {
    async move {
        let s = stamped_requests(
            "envoy_query_stamped_value_absent_from_access_log_wire",
            plane,
        )
        .await;
        let obs = s.handle.obs.as_ref();
        assert!(
            leaks(obs, &[s.marker.as_str()])
                .iter()
                .any(|l| l.starts_with("access-log")),
            "positive control: the scan does not see the request path in the access-log entries"
        );
        let found = leaks(obs, &[s.query_secret]);
        assert!(found.is_empty(), "{found:?}");
    }
    .boxed()
}

struct Stamped {
    handle: crate::plane::PlaneHandle,
    hdr_secret: &'static str,
    query_secret: &'static str,
    token: String,
    marker: String,
}

/// Runs a header-stamped, a query-stamped and a TLS-failing request and waits for their access-log entries.
async fn stamped_requests(name: &str, plane: &dyn DataPlane) -> Stamped {
    let (hdr_secret, query_secret) = ("s3cret-hdr-wire", "s3cret-query-wire");
    let up = spawn_http(Reply::Ok).await;
    let pki = Pki::new(&["a.test"], &[]);
    let tls = spawn_tls(Reply::Ok, &pki).await;
    let mut fx = Fixtures::new();
    fx.ca_pem = Some(pki.ca_pem.clone());
    fx.secrets.put_file("hdr-secret", "token", hdr_secret);
    fx.secrets.put_file("query-secret", "token", query_secret);
    let hid = format!("hdr-{}", slug(name));
    let qid = format!("qry-{}", slug(name));
    let tid = format!("tls-{}", slug(name));
    fx.entries.push(host_entry(
        &hid,
        &up,
        Some("hdr-secret"),
        CredentialPosition::Header,
    ));
    fx.entries.push(host_entry(
        &qid,
        &up,
        Some("query-secret"),
        CredentialPosition::Query {
            param: "api_key".to_string(),
        },
    ));
    let mut e = host_entry(&tid, &tls, Some("hdr-secret"), CredentialPosition::Header);
    e.scheme = kubeclaw_broker::UpstreamScheme::Https;
    set_host(&mut e, "b.test", tls.port());
    fx.resolver
        .set("b.test", &[std::net::IpAddr::V4(local_ip())]);
    fx.entries.push(e);
    let token = fx.token("job-1", "user:alice", &[&hid, &qid, &tid]);
    let handle = plane.start(fx).await.expect("plane starts");
    let w = handle.workload;
    let marker = "path-marker-zzz".to_string();
    for (target, want) in [
        (format!("/{hid}/{marker}"), 200),
        (format!("/{qid}/{marker}?keep=1"), 200),
        (format!("/{tid}/{marker}"), 502),
    ] {
        let r = send(w, RawReq::get(&target).token(&token))
            .await
            .expect("response");
        assert_eq!(r.status, want, "{target}: {}", r.text());
    }
    assert!(
        up.seen().iter().any(|s| s.target.contains(query_secret)),
        "the query-stamped request did carry its secret upstream"
    );
    // The access log of the last request arrives after its response: wait until three entries name the marker.
    let obs = handle.obs.clone();
    let deadline = tokio::time::Instant::now() + WAIT;
    while obs
        .wire_entries()
        .iter()
        .filter(|e| e.windows(marker.len()).any(|w| w == marker.as_bytes()))
        .count()
        < 3
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Stamped {
        handle,
        hdr_secret,
        query_secret,
        token,
        marker,
    }
}

/// What Envoy's codec answers for the bytes of `cases::codec::DIFFERENCES`, which hyper reads differently.
fn envoy_codec_answers_are_pinned(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        use super::codec::{run_probes, Probe};
        use crate::contract::NOT_FOUND;
        const PINNED: &[Probe] = &[
            Probe {
                what: "HTTP/1.1 without a host header: 400",
                bytes: b"GET /x HTTP/1.1\r\n\r\n",
                status: 400,
                body: "",
            },
            Probe {
                what: "a host header with a space: 400",
                bytes: b"GET /x HTTP/1.1\r\nhost: a b\r\n\r\n",
                status: 400,
                body: "",
            },
            Probe {
                what: "content-length with chunked: 400",
                bytes: b"GET /x HTTP/1.1\r\nhost: a\r\ncontent-length: 5\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n",
                status: 400,
                body: "",
            },
            Probe {
                what: "an HTTP version that does not exist (2.0) is read as 1.0 and served",
                bytes: b"GET /x HTTP/2.0\r\nhost: a\r\n\r\n",
                status: 404,
                body: NOT_FOUND,
            },
            Probe {
                what: "two spaces in the request line are normalised and served",
                bytes: b"GET  /x  HTTP/1.1\r\nhost: a\r\n\r\n",
                status: 404,
                body: NOT_FOUND,
            },
            Probe {
                what: "a broken chunk header: an empty 400",
                bytes: b"POST /x HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n",
                status: 400,
                body: "",
            },
            Probe {
                what: "asterisk-form OPTIONS: an empty 404 from the router",
                bytes: b"OPTIONS * HTTP/1.1\r\nhost: a\r\n\r\n",
                status: 404,
                body: "",
            },
            Probe {
                what: "asterisk-form GET: an empty 400",
                bytes: b"GET * HTTP/1.1\r\nhost: a\r\n\r\n",
                status: 400,
                body: "",
            },
        ];
        run_probes(plane, PINNED).await;
    }
    .boxed()
}

/// The refusal of a credential position Envoy cannot stamp (D4, spec 5.4), through the real Envoy: a header-position
/// entry is served (control), and each of the `body`, `basic` and `json_body` static positions and the dynamic `body`
/// and `json_body` positions is answered 403 `unsupported_position` with its audit line and event, and the upstream is
/// never touched (so a request carrying the caller's own `token=` or `api_key` value goes nowhere).
fn envoy_unsupported_positions_are_refused_untouched(plane: &dyn DataPlane) -> BoxFuture<'_, ()> {
    async move {
        use super::dynamic::{position_request, setup_many};
        const FORM: (&str, &str) = ("content-type", "application/x-www-form-urlencoded");
        const REFUSED: &str = "credential position not supported by this data plane";
        let name = "envoy_unsupported_positions_are_refused_untouched";
        let mut fx = Fixtures::new();
        fx.secrets.put_file("up-secret", "token", "s3cret-pos");
        // One upstream and entry per static position; the header entry is the control.
        let mut statics = Vec::new();
        for (word, position, body) in [
            ("header", CredentialPosition::Header, ""),
            (
                "body",
                CredentialPosition::Body {
                    field: "token".to_string(),
                },
                "token=evil&a=1",
            ),
            (
                "basic",
                CredentialPosition::Basic {
                    username_field: "user".to_string(),
                },
                "user=alice",
            ),
            (
                "json",
                CredentialPosition::JsonBody {
                    field: "api_key".to_string(),
                },
                "{\"api_key\":\"evil\"}",
            ),
        ] {
            let up = spawn_http(Reply::Ok).await;
            let id = format!("up-{}-{word}", slug(name));
            fx.entries
                .push(host_entry(&id, &up, Some("up-secret"), position));
            statics.push((word, id, up, body));
        }
        let ids: Vec<&str> = statics.iter().map(|(_, id, _, _)| id.as_str()).collect();
        let token = fx.token("job-1", "user:alice", &ids);
        // The dynamic services, one per refused position, on one upstream and under one token.
        let (dyn_up, dyn_token, services) = setup_many(
            &mut fx,
            &[
                ServicePosition::Body {
                    field: "token".to_string(),
                },
                ServicePosition::JsonBody {
                    field: "api_key".to_string(),
                },
            ],
        )
        .await;
        let handle = plane.start(fx).await.expect("plane starts");
        let (w, obs) = (handle.workload, handle.obs.clone());

        for (word, id, up, body) in &statics {
            let mut req = RawReq::get(&format!("/{id}/submit")).token(&token);
            if !body.is_empty() {
                let ctype = if *word == "json" {
                    ("content-type", "application/json")
                } else {
                    FORM
                };
                req = req.method("POST").header(ctype.0, ctype.1).body(*body);
            }
            let r = send(w, req).await.expect("response");
            if *word == "header" {
                assert_eq!((r.status, r.text().as_str()), (200, "up-ok"), "control");
                assert_eq!(up.hits(), 1, "control reached its upstream");
                continue;
            }
            assert_eq!((r.status, r.text().as_str()), (403, REFUSED), "{word}");
            assert_eq!(up.hits(), 0, "{word}: the upstream saw the request");
            expect_unsupported(obs.as_ref(), id, word).await;
        }
        for (position, svc) in &services {
            let r = send(w, position_request(position, *svc, &dyn_token))
                .await
                .expect("response");
            assert_eq!(
                (r.status, r.text().as_str()),
                (403, REFUSED),
                "{position:?}"
            );
            assert_eq!(
                dyn_up.hits(),
                0,
                "{position:?}: the upstream saw the request"
            );
            expect_unsupported(
                obs.as_ref(),
                &format!("svc:{svc}"),
                &format!("{position:?}"),
            )
            .await;
        }
    }
    .boxed()
}

/// One audit line with `reason=unsupported_position` and one event of that reason for `entry`.
async fn expect_unsupported(obs: &dyn Observe, entry: &str, what: &str) {
    let line = wait_audit(obs, entry, "reason=unsupported_position").await;
    assert!(
        line.is_some(),
        "{what}: no audit line in {:?}",
        obs.audit_lines(entry)
    );
    let event = wait_event_matching(obs, entry, |e| e.reason == "unsupported_position").await;
    assert!(
        event.is_some(),
        "{what}: no event in {:?}",
        obs.events(entry)
    );
}
