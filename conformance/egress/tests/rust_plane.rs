use conformance_egress::{run_area, serial, Area, RustPlane};

#[tokio::test(flavor = "multi_thread")]
async fn rust_plane_path() {
    let _serial = serial().await;
    let r = run_area(&RustPlane::new(), Area::Path).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_plane_public() {
    let _serial = serial().await;
    let r = run_area(&RustPlane::new(), Area::Public).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_plane_dynamic() {
    let _serial = serial().await;
    let r = run_area(&RustPlane::new(), Area::Dynamic).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_plane_connect() {
    let _serial = serial().await;
    let r = run_area(&RustPlane::new(), Area::Connect).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_plane_websocket() {
    let _serial = serial().await;
    let r = run_area(&RustPlane::new(), Area::WebSocket).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_plane_errors() {
    let _serial = serial().await;
    let r = run_area(&RustPlane::new(), Area::Errors).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_plane_headers() {
    let _serial = serial().await;
    let r = run_area(&RustPlane::new(), Area::Headers).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_plane_observability() {
    let _serial = serial().await;
    let r = run_area(&RustPlane::new(), Area::Observability).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_plane_scope() {
    let _serial = serial().await;
    let r = run_area(&RustPlane::new(), Area::Scope).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a second non-loopback IPv4 address on the host"]
async fn rust_plane_scope_second_address() {
    let _serial = serial().await;
    let r = run_area(&RustPlane::new(), Area::ScopeSecondAddress).await;
    assert!(r.failed.is_empty(), "{:#?}", r.failed);
    assert!(!r.passed.is_empty());
}
