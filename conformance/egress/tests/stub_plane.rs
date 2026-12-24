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

#[tokio::test(flavor = "multi_thread")]
async fn stub_fails_every_scope_case() {
    let _serial = serial().await;
    let r = run_area(&AcceptAllPlane, Area::Scope).await;
    assert!(r.passed.is_empty(), "{:?}", r.passed);
    assert!(!r.failed.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn stub_fails_every_scope_second_address_case() {
    let _serial = serial().await;
    let r = run_area(&AcceptAllPlane, Area::ScopeSecondAddress).await;
    assert!(r.passed.is_empty(), "{:?}", r.passed);
    assert!(!r.failed.is_empty());
}

/// The Envoy-only cases are skipped by `run_area` on any other plane, so each is run here directly: a plane that
/// admits everything and exposes nothing must fail every one of them.
#[tokio::test(flavor = "multi_thread")]
async fn stub_fails_every_envoy_only_case() {
    use futures_util::FutureExt;
    let _serial = serial().await;
    let envoy_only: Vec<_> = conformance_egress::cases::all()
        .into_iter()
        .filter(|c| c.area == Area::Envoy)
        .collect();
    assert!(envoy_only.len() >= 6, "{}", envoy_only.len());
    for case in envoy_only {
        let outcome = std::panic::AssertUnwindSafe((case.run)(&AcceptAllPlane))
            .catch_unwind()
            .await;
        assert!(outcome.is_err(), "the stub passed {}", case.name);
    }
}
