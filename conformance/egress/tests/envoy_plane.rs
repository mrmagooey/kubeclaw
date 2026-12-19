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
