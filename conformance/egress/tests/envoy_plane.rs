//! The egress conformance suite against Envoy in docker (spec 6, N3). Docker is required: a missing daemon or image
//! fails the test, it never skips. Run with `scripts/ci.sh conformance-envoy`.

use conformance_egress::planes::envoy::EnvoyPlane;
use conformance_egress::{run_area, serial, Area};
use kubeclaw_broker::envoy::testkit::docker_available;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn envoy_plane_path() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let r = run_area(&EnvoyPlane::new(), Area::Path).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn envoy_plane_public() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let r = run_area(&EnvoyPlane::new(), Area::Public).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn envoy_plane_dynamic() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let r = run_area(&EnvoyPlane::new(), Area::Dynamic).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn envoy_plane_connect() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let r = run_area(&EnvoyPlane::new(), Area::Connect).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn envoy_plane_websocket() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let r = run_area(&EnvoyPlane::new(), Area::WebSocket).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn envoy_plane_errors() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let r = run_area(&EnvoyPlane::new(), Area::Errors).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn envoy_plane_headers() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let r = run_area(&EnvoyPlane::new(), Area::Headers).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn envoy_plane_observability() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let r = run_area(&EnvoyPlane::new(), Area::Observability).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn envoy_plane_scope() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let r = run_area(&EnvoyPlane::new(), Area::Scope).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker, the pinned Envoy image and a second non-loopback IPv4 address on the host"]
async fn envoy_plane_scope_second_address() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let r = run_area(&EnvoyPlane::new(), Area::ScopeSecondAddress).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

/// Two starts on one plane are independent: both serve, and dropping one leaves the other serving.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn envoy_plane_concurrent_starts_are_independent() {
    use conformance_egress::{DataPlane, Fixtures};
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let plane = EnvoyPlane::new();
    let (a, b) = tokio::join!(plane.start(Fixtures::new()), plane.start(Fixtures::new()));
    let (a, b) = (a.expect("start a"), b.expect("start b"));
    let status = |addr: std::net::SocketAddr| async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(addr).await.expect("connect");
        s.write_all(b"GET /nope/x HTTP/1.1\r\nhost: t\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf)
            .lines()
            .next()
            .unwrap_or("")
            .to_string()
    };
    for h in [&a, &b] {
        let line = status(h.workload).await;
        assert!(line.starts_with("HTTP/1.1 "), "{line}");
    }
    let b_addr = b.workload;
    drop(a);
    let line = status(b_addr).await;
    assert!(line.starts_with("HTTP/1.1 "), "after dropping a: {line}");
    plane
        .restart_decision()
        .await
        .expect("restart the live start");
    let line = status(b_addr).await;
    assert!(line.starts_with("HTTP/1.1 "), "after restart: {line}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker and the pinned Envoy image"]
async fn envoy_plane_envoy_only() {
    docker_available().expect("docker and the pinned Envoy image");
    let _serial = serial().await;
    let r = run_area(&EnvoyPlane::new(), Area::Envoy).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}
