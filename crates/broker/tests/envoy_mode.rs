//! Integration: the real `kubeclaw-broker` binary in `KUBECLAW_BROKER_DATA_PLANE=envoy` mode serves only its loopback
//! services (spec 5.9): gRPC authz/health, the control router, the health-only listener, and no 8443.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kubeclaw_broker::envoy::api::envoy::config::core::v3::{HeaderMap, HeaderValue};
use kubeclaw_broker::envoy::api::envoy::service::auth::v3::{
    attribute_context::{HttpRequest, Request as AttrRequest},
    check_response::HttpResponse,
    AttributeContext, CheckRequest, CheckResponse,
};
use kubeclaw_test_support::ports::{reserve_port, ReservedPort};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tonic_health::pb::{
    health_check_response::ServingStatus, health_client::HealthClient, HealthCheckRequest,
};

struct Broker {
    child: Child,
    authz: u16,
    router: u16,
    health: u16,
    main: u16,
    /// Every port the broker was given, held until it is killed (after `drop`).
    _ports: Vec<ReservedPort>,
    dir: tempfile::TempDir,
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(dir: &std::path::Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"));
    c.env("KUBECLAW_CATALOG_PATH", dir.join("catalog.json"))
        .env("KUBECLAW_KEYRING_PATH", dir.join("keyring.json"))
        .env("KUBECLAW_SECRETS_DIR", dir)
        .env("KUBECLAW_BROKER_DATA_PLANE", "envoy")
        .env_remove("KUBECLAW_BROKER_METRICS_BIND");
    c
}

fn prepare() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("catalog.json"),
        r#"{"entries":[{"id":"anthropic","host":"api.anthropic.com","port":443,"position":"header","base_url_envs":{},"credential_ref":{"kind":"Secret","name":"s","key":"k"}}]}"#,
    )
    .unwrap();
    let init = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
        .arg("init-keyring")
        .arg(dir.path().join("keyring.json"))
        .output()
        .unwrap();
    assert!(init.status.success(), "init-keyring failed");
    dir
}

async fn start() -> Broker {
    start_with(Duration::from_millis(50), false).await
}

/// Spawns the broker and polls `/healthz` every `poll`; with `check_grpc`, the first 200 must be followed at once by a
/// SERVING `grpc.health.v1` answer on the authz port.
async fn start_with(poll: Duration, check_grpc: bool) -> Broker {
    let dir = prepare();
    let ports: Vec<ReservedPort> = (0..5).map(|_| reserve_port()).collect();
    let [authz, router, health, main, internal] = [0, 1, 2, 3, 4].map(|i| ports[i].port);
    let stderr = std::fs::File::create(dir.path().join("stderr")).unwrap();
    let child = command(dir.path())
        .env("KUBECLAW_BROKER_AUTHZ_BIND", format!("127.0.0.1:{authz}"))
        .env("KUBECLAW_BROKER_ROUTER_BIND", format!("127.0.0.1:{router}"))
        .env("KUBECLAW_BROKER_HEALTH_BIND", format!("127.0.0.1:{health}"))
        // Where the Rust plane would listen: nothing may bind it in Envoy mode. The reservation keeps any other
        // listener off it too, so a refused connection there can only mean the broker did not bind it.
        .env("KUBECLAW_BROKER_BIND", format!("127.0.0.1:{main}"))
        .env("KUBECLAW_INTERNAL_LISTEN", format!("127.0.0.1:{internal}"))
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .expect("spawn kubeclaw-broker");
    let mut b = Broker {
        child,
        authz,
        router,
        health,
        main,
        _ports: ports,
        dir,
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if get(b.health, "/healthz")
            .await
            .is_some_and(|r| r.starts_with("HTTP/1.1 200"))
        {
            if check_grpc {
                let mut health = HealthClient::new(channel(b.authz).await);
                let r = health
                    .check(HealthCheckRequest {
                        service: String::new(),
                    })
                    .await
                    .expect("grpc health answers at the first healthz 200")
                    .into_inner();
                assert_eq!(r.status, ServingStatus::Serving as i32);
            }
            return b;
        }
        if let Some(st) = b.child.try_wait().unwrap() {
            let err = std::fs::read_to_string(b.dir.path().join("stderr")).unwrap_or_default();
            panic!("broker exited during startup: {st}; stderr:\n{err}");
        }
        assert!(Instant::now() < deadline, "broker never served /healthz");
        tokio::time::sleep(poll).await;
    }
}

/// One `GET` on 127.0.0.1:`port`; the whole raw response, or `None` when nothing answers.
async fn get(port: u16, path: &str) -> Option<String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).await.ok()?;
    Some(out)
}

fn status_line(raw: &str) -> &str {
    raw.lines().next().unwrap_or("")
}

#[tokio::test]
async fn health_listener_serves_healthz_only() {
    let b = start().await;
    let ok = get(b.health, "/healthz").await.unwrap();
    assert!(status_line(&ok).starts_with("HTTP/1.1 200"), "{ok}");
    for path in ["/keys", "/keys.jwks", "/verify/x", "/anything"] {
        let r = get(b.health, path).await.unwrap();
        assert!(status_line(&r).starts_with("HTTP/1.1 404"), "{path}: {r}");
    }
}

#[tokio::test]
async fn router_serves_the_control_routes_and_has_no_proxy_fallback() {
    let b = start().await;
    let keys = get(b.router, "/keys").await.unwrap();
    assert!(status_line(&keys).starts_with("HTTP/1.1 200"), "{keys}");
    assert!(
        keys.contains("\"k1\""),
        "the keyring's kid is served: {keys}"
    );
    let jwks = get(b.router, "/keys.jwks").await.unwrap();
    assert!(status_line(&jwks).starts_with("HTTP/1.1 200"), "{jwks}");
    let healthz = get(b.router, "/healthz").await.unwrap();
    assert!(
        status_line(&healthz).starts_with("HTTP/1.1 200"),
        "{healthz}"
    );
    // No proxy fallback: an unknown path is a plain 404, not the credential proxy's answer.
    let any = get(b.router, "/anything").await.unwrap();
    assert!(status_line(&any).starts_with("HTTP/1.1 404"), "{any}");
    assert!(!any.contains("x-kubeclaw"), "{any}");
}

#[tokio::test]
async fn the_rust_planes_listener_is_not_bound() {
    let b = start().await;
    assert!(
        TcpStream::connect(("127.0.0.1", b.main)).await.is_err(),
        "Envoy mode must not bind KUBECLAW_BROKER_BIND"
    );
}

async fn channel(port: u16) -> tonic::transport::Channel {
    tonic::transport::Channel::from_shared(format!("http://127.0.0.1:{port}"))
        .unwrap()
        .connect()
        .await
        .unwrap()
}

#[tokio::test]
async fn grpc_health_is_serving_and_a_denied_check_answers_401() {
    let b = start().await;
    let ch = channel(b.authz).await;
    let mut health = HealthClient::new(ch.clone());
    for service in [
        "",
        "envoy.service.auth.v3.Authorization",
        "envoy.service.accesslog.v3.AccessLogService",
    ] {
        let r = health
            .check(HealthCheckRequest {
                service: service.to_string(),
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r.status, ServingStatus::Serving as i32, "{service}");
    }

    // No capability token: the decision refuses, and the adapter answers with a DeniedHttpResponse.
    let hv = |k: &str, v: &str| HeaderValue {
        key: k.into(),
        value: v.into(),
        raw_value: vec![],
    };
    let req = CheckRequest {
        attributes: Some(AttributeContext {
            request: Some(AttrRequest {
                time: None,
                http: Some(HttpRequest {
                    method: "GET".into(),
                    path: "/anthropic/v1/messages".into(),
                    host: "broker.test".into(),
                    header_map: Some(HeaderMap {
                        headers: vec![
                            hv(":method", "GET"),
                            hv(":authority", "broker.test"),
                            hv(":path", "/anthropic/v1/messages"),
                        ],
                    }),
                    ..Default::default()
                }),
            }),
            ..Default::default()
        }),
    };
    let mut grpc = tonic::client::Grpc::new(ch);
    grpc.ready().await.unwrap();
    let resp: CheckResponse = grpc
        .unary(
            tonic::Request::new(req),
            tonic::codegen::http::uri::PathAndQuery::from_static(
                "/envoy.service.auth.v3.Authorization/Check",
            ),
            tonic::codec::ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();
    match resp.http_response {
        Some(HttpResponse::DeniedResponse(d)) => {
            assert_eq!(d.status.unwrap().code, 401);
        }
        // Never format a CheckResponse: its Debug output carries header values.
        _ => panic!("expected a DeniedHttpResponse"),
    }
}

#[tokio::test]
async fn sigterm_exits_zero() {
    let mut b = start().await;
    assert_eq!(unsafe { libc::kill(b.child.id() as i32, libc::SIGTERM) }, 0);
    let deadline = Instant::now() + Duration::from_secs(10);
    let st = loop {
        if let Some(st) = b.child.try_wait().unwrap() {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "broker did not exit after SIGTERM"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(st.success(), "expected exit 0, got {st}");
}

#[test]
fn a_non_loopback_authz_bind_refuses_to_start() {
    let dir = prepare();
    let [router, health, main, internal] = [(); 4].map(|_| reserve_port());
    let out = command(dir.path())
        .env("KUBECLAW_BROKER_AUTHZ_BIND", "0.0.0.0:18081")
        .env("KUBECLAW_BROKER_ROUTER_BIND", router.addr().to_string())
        .env("KUBECLAW_BROKER_HEALTH_BIND", health.addr().to_string())
        .env("KUBECLAW_BROKER_BIND", main.addr().to_string())
        .env("KUBECLAW_INTERNAL_LISTEN", internal.addr().to_string())
        .output()
        .unwrap();
    assert!(!out.status.success(), "must exit non-zero");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("loopback"), "{err}");
}

#[test]
fn an_unknown_data_plane_refuses_to_start_naming_the_variable() {
    let dir = prepare();
    let out = command(dir.path())
        .env("KUBECLAW_BROKER_DATA_PLANE", "bogus")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("KUBECLAW_BROKER_DATA_PLANE"), "{err}");
}

#[test]
fn write_roots_subcommand_writes_the_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ca.pem");
    let out = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
        .arg("write-roots")
        .arg(&path)
        .env_remove("KUBECLAW_DYNAMIC_CA_BUNDLE")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.matches("-----BEGIN CERTIFICATE-----").count() >= 100);
    let none = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
        .arg("write-roots")
        .output()
        .unwrap();
    assert!(!none.status.success());
}

/// `/healthz` on the health port is 200 only once the gRPC listener accepts: the first 200 of a tight poll is followed
/// at once by a SERVING check on the authz port (the pod is not Ready while Envoy's authz health check would fail).
#[tokio::test]
async fn healthz_is_200_only_after_the_grpc_listener_accepts() {
    for _ in 0..10 {
        let _b = start_with(Duration::from_millis(1), true).await;
    }
}
