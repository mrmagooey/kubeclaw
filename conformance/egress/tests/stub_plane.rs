use conformance_egress::{run_area, serial, AcceptAllPlane, Area};

#[tokio::test(flavor = "multi_thread")]
async fn stub_fails_every_path_case() {
    let _serial = serial().await;
    let r = run_area(&AcceptAllPlane, Area::Path).await;
    assert!(r.passed.is_empty(), "{:?}", r.passed);
    assert!(!r.failed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn stub_fails_every_public_case() {
    let _serial = serial().await;
    let r = run_area(&AcceptAllPlane, Area::Public).await;
    assert!(r.passed.is_empty(), "{:?}", r.passed);
    assert!(!r.failed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn stub_fails_every_dynamic_case() {
    let _serial = serial().await;
    let r = run_area(&AcceptAllPlane, Area::Dynamic).await;
    assert!(r.passed.is_empty(), "{:?}", r.passed);
    assert!(!r.failed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn stub_fails_every_connect_case() {
    let _serial = serial().await;
    let r = run_area(&AcceptAllPlane, Area::Connect).await;
    assert!(r.passed.is_empty(), "{:?}", r.passed);
    assert!(!r.failed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn stub_fails_every_websocket_case() {
    let _serial = serial().await;
    let r = run_area(&AcceptAllPlane, Area::WebSocket).await;
    assert!(r.passed.is_empty(), "{:?}", r.passed);
    assert!(!r.failed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn stub_fails_every_errors_case() {
    let _serial = serial().await;
    let r = run_area(&AcceptAllPlane, Area::Errors).await;
    assert!(r.passed.is_empty(), "{:?}", r.passed);
    assert!(!r.failed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn stub_fails_every_headers_case() {
    let _serial = serial().await;
    let r = run_area(&AcceptAllPlane, Area::Headers).await;
    assert!(r.passed.is_empty(), "{:?}", r.passed);
    assert!(!r.failed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn stub_fails_every_observability_case() {
    let _serial = serial().await;
    let r = run_area(&AcceptAllPlane, Area::Observability).await;
    assert!(r.passed.is_empty(), "{:?}", r.passed);
    assert!(!r.failed.is_empty());
}
