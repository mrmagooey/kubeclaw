//! The opt-in metrics router on an ephemeral port (docs/specs/2026-11-23-v2-metrics-endpoint.md section 5).
use kubeclaw_coordinator::turn::agent::run_metrics;

async fn serve() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, kubeclaw_coordinator::metrics::router()).await.unwrap() });
    format!("http://{addr}")
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

async fn sample(base: &str, needle: &str) -> u64 {
    let body = client().get(format!("{base}/metrics")).send().await.unwrap().text().await.unwrap();
    body.lines().find_map(|l| l.strip_prefix(needle)).unwrap_or_else(|| panic!("{needle} missing: {body}")).trim().parse().unwrap()
}

#[tokio::test]
async fn get_metrics_is_200_with_the_exposition_headers() {
    let base = serve().await;
    let r = client().get(format!("{base}/metrics")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "text/plain; version=0.0.4; charset=utf-8");
    assert_eq!(r.headers()["cache-control"], "no-store");
    let body = r.text().await.unwrap();
    assert!(body.contains("# TYPE kubeclaw_turn_output_truncated_total counter"), "{body}");
}

#[tokio::test]
async fn the_run_counter_increases_after_a_recorded_run() {
    let base = serve().await;
    let needle = "kubeclaw_agent_runs_total{profile=\"metrics_endpoint_it\",mode=\"foreground\",status=\"completed\",started_by=\"model\"} ";
    run_metrics::record_run("metrics_endpoint_it", "foreground", "completed", "model", 10, 1, 1);
    let before = sample(&base, needle).await;
    run_metrics::record_run("metrics_endpoint_it", "foreground", "completed", "model", 10, 1, 1);
    assert_eq!(sample(&base, needle).await, before + 1);
}

#[tokio::test]
async fn other_methods_are_405_and_other_paths_are_404() {
    let base = serve().await;
    let c = client();
    assert_eq!(c.post(format!("{base}/metrics")).body("x").send().await.unwrap().status(), 405);
    assert_eq!(c.head(format!("{base}/metrics")).send().await.unwrap().status(), 405);
    assert_eq!(c.put(format!("{base}/metrics")).send().await.unwrap().status(), 405);
    assert_eq!(c.get(format!("{base}/healthz")).send().await.unwrap().status(), 404);
    assert_eq!(c.get(format!("{base}/nope")).send().await.unwrap().status(), 404);
    assert_eq!(c.get(format!("{base}/metrics/x")).send().await.unwrap().status(), 404);
    assert_eq!(c.get(format!("{base}/")).send().await.unwrap().status(), 404);
}

/// A large POST body is never read: the 405 comes back promptly rather than after the body is consumed.
#[tokio::test]
async fn a_large_post_body_gets_405_promptly() {
    let base = serve().await;
    let started = std::time::Instant::now();
    let r = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client().post(format!("{base}/metrics")).body(vec![b'x'; 8 * 1024 * 1024]).send(),
    )
    .await
    .expect("405 within 5 s")
    .unwrap();
    assert_eq!(r.status(), 405);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[tokio::test]
async fn probe_series_exist_with_help_and_type_lines() {
    let base = serve().await;
    let body = client().get(format!("{base}/metrics")).send().await.unwrap().text().await.unwrap();
    for (name, kind) in [
        ("kubeclaw_signal_bus_probe_failures_total", "counter"),
        ("kubeclaw_signal_bus_probe_send_failures_total", "counter"),
        ("kubeclaw_signal_bus_probe_roundtrip_seconds", "gauge"),
    ] {
        assert!(body.contains(&format!("# HELP {name} ")), "{name} HELP missing: {body}");
        assert!(body.contains(&format!("# TYPE {name} {kind}")), "{name} TYPE missing");
    }
}
