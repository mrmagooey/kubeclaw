//! G6c capability health, integration level (docs/specs/2026-10-08-v2-capability-health.md section 15.2): real Postgres,
//! the real handle, later tasks add the prober, the breaker and the admin routes to this file.
use chrono::{DateTime, Utc};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::capability::health::{CapabilityHealth, Clock, Observation, Status};
use kubeclaw_coordinator::capability::probe::{probe_once, run_capability_prober, ProbeConfig};
use kubeclaw_coordinator::capability::ErrorClass;
use kubeclaw_coordinator::{FakeCapability, HttpMcpClient};
use kubeclaw_store::capability_health as store;
use kubeclaw_store::registry::{put_capability, CapabilityManifest};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wiremock::{matchers::method, Mock, MockServer, Respond, ResponseTemplate};

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

fn manifest(name: &str, endpoint: &str) -> CapabilityManifest {
    CapabilityManifest {
        name: name.to_string(),
        image: format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
        endpoint: endpoint.to_string(),
        credentials: vec![],
        hooks: vec![],
        uses: Default::default(),
        identity_claims: None,
        workload: None,
    }
}

async fn seed(pool: &PgPool, name: &str) {
    put_capability(
        pool,
        &manifest(
            name,
            &format!("http://{name}.acme.svc.cluster.local:8080/mcp"),
        ),
    )
    .await
    .unwrap();
}

#[derive(Clone)]
struct ManualClock(Arc<Mutex<DateTime<Utc>>>);
impl ManualClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Utc::now())))
    }
    fn advance(&self, secs: i64) {
        *self.0.lock().unwrap() += chrono::Duration::seconds(secs);
    }
    fn clock(&self) -> Clock {
        let t = self.0.clone();
        Arc::new(move || *t.lock().unwrap())
    }
}

fn fail503() -> Observation {
    Observation::Failure(ErrorClass::Http5xx, Some(503))
}

#[tokio::test]
async fn a_restart_keeps_an_unreachable_capability_hidden() {
    let (pool, _c) = test_pool().await;
    seed(&pool, "docs").await;
    seed(&pool, "calm").await;
    // A FROZEN clock: every observation (and every spawned write) carries the SAME `updated_at`, so only the `seq` ordering
    // (Correction C2) can make the third failure win; the spawned writes may run in any order.
    let h = CapabilityHealth::new_with_clock(pool.clone(), ManualClock::new().clock());
    let e = h.epoch("docs");
    for _ in 0..3 {
        h.record("docs", e, fail503());
    }
    h.record("calm", h.epoch("calm"), Observation::Success);
    h.wait_for_writes().await;
    let row = store::get(&pool, "docs")
        .await
        .unwrap()
        .expect("the unreachable row was written");
    assert_eq!(
        (
            row.status.as_str(),
            row.consecutive_failures,
            row.last_error.as_deref()
        ),
        ("unreachable", 3, Some("http_503"))
    );

    // "Restart": a brand-new handle loaded from the table, before any tick or observation.
    let restarted = CapabilityHealth::load(pool.clone()).await.unwrap();
    assert!(
        restarted.is_unreachable("docs"),
        "hysteresis survives a restart: hidden from the first turn"
    );
    let s = restarted.snapshot("docs").unwrap();
    assert_eq!(
        (s.status, s.consecutive_failures, s.last_error.as_deref()),
        (Status::Unreachable, 3, Some("http_503"))
    );
    // Positive control: a healthy row restores as healthy, and a capability with no row is unknown (not hidden).
    assert!(!restarted.is_unreachable("calm"));
    assert_eq!(restarted.snapshot("calm").unwrap().status, Status::Healthy);
    assert_eq!(restarted.snapshot("never-registered"), None);
}

#[tokio::test]
async fn a_restart_continues_the_write_sequence_instead_of_restarting_it() {
    let (pool, _c) = test_pool().await;
    seed(&pool, "docs").await;
    let h = CapabilityHealth::new_with_clock(pool.clone(), ManualClock::new().clock());
    let e = h.epoch("docs");
    for _ in 0..3 {
        h.record("docs", e, fail503());
    }
    h.wait_for_writes().await;
    let before = store::get(&pool, "docs").await.unwrap().unwrap();
    assert_eq!(before.seq, 3, "three state changes, three sequence numbers");
    // "Restart": a counter that restarted at 0 would issue seq 1, which the table refuses (3 > 1) and the recovery below
    // would silently never be persisted.
    let restarted = CapabilityHealth::load(pool.clone()).await.unwrap();
    let e2 = restarted.epoch("docs");
    restarted.record("docs", e2, Observation::Success);
    restarted.wait_for_writes().await;
    let after = store::get(&pool, "docs").await.unwrap().unwrap();
    assert_eq!(
        after.status, "healthy",
        "the post-restart recovery was persisted"
    );
    assert!(
        after.seq > before.seq,
        "{} must continue after {}",
        after.seq,
        before.seq
    );
}

#[tokio::test]
async fn a_degraded_row_keeps_its_failure_count_across_a_restart() {
    let (pool, _c) = test_pool().await;
    seed(&pool, "docs").await;
    let h = CapabilityHealth::new(pool.clone());
    let e = h.epoch("docs");
    h.record("docs", e, fail503());
    h.record("docs", e, fail503());
    h.wait_for_writes().await;
    let restarted = CapabilityHealth::load(pool.clone()).await.unwrap();
    assert!(
        !restarted.is_unreachable("docs"),
        "degraded is still dialled"
    );
    // One more failure after the restart is the THIRD in a row: the count was restored, not restarted.
    let e2 = restarted.epoch("docs");
    restarted.record("docs", e2, fail503());
    assert!(restarted.is_unreachable("docs"));
}

#[tokio::test]
async fn writes_follow_the_throttle_and_a_failed_capability_row_is_never_resurrected() {
    let (pool, _c) = test_pool().await;
    seed(&pool, "docs").await;
    let m = ManualClock::new();
    let h = CapabilityHealth::new_with_clock(pool.clone(), m.clock());
    let e = h.epoch("docs");
    for _ in 0..50 {
        h.record("docs", e, Observation::Success);
    }
    h.wait_for_writes().await;
    assert_eq!(h.writes_started(), 1, "50 rapid successes: one write");
    let first = store::get(&pool, "docs").await.unwrap().unwrap();
    m.advance(61);
    h.record("docs", e, Observation::Success);
    h.wait_for_writes().await;
    let second = store::get(&pool, "docs").await.unwrap().unwrap();
    assert!(
        second.updated_at > first.updated_at,
        "61 s later the row was refreshed"
    );

    // A capability that is not registered: the record is accepted in memory and the table stays clean.
    h.record("ghost", h.epoch("ghost"), Observation::Success);
    h.wait_for_writes().await;
    assert!(
        store::get(&pool, "ghost").await.unwrap().is_none(),
        "the EXISTS guard keeps a deleted/unknown name out of the table"
    );
}

// ---------- the prober (Task 4) ----------

/// A wiremock capability whose answer is switched at run time: 200 = a valid MCP server, anything else = that status.
struct Toggle(Arc<AtomicU16>);
impl Respond for Toggle {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let status = self.0.load(Ordering::SeqCst);
        if status != 200 {
            return ResponseTemplate::new(status).set_body_string("SECRET-BODY-TEXT");
        }
        let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
        let result = if body["method"] == "tools/list" {
            json!({"tools": [{"name": "search", "description": "d", "inputSchema": {"type": "object"}}]})
        } else {
            json!({})
        };
        ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
    }
}

async fn toggled_capability(
    pool: &PgPool,
    name: &str,
    status: u16,
) -> (MockServer, Arc<AtomicU16>) {
    let server = MockServer::start().await;
    let switch = Arc::new(AtomicU16::new(status));
    Mock::given(method("POST"))
        .respond_with(Toggle(switch.clone()))
        .mount(&server)
        .await;
    put_capability(pool, &manifest(name, &server.uri()))
        .await
        .unwrap();
    (server, switch)
}

fn cfg() -> ProbeConfig {
    ProbeConfig {
        timeout: Duration::from_secs(3),
        ..ProbeConfig::default()
    }
}

async fn methods_received(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            serde_json::from_slice::<Value>(&r.body).unwrap()["method"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

#[tokio::test]
async fn the_prober_walks_unknown_healthy_degraded_unreachable_healthy() {
    let (pool, _c) = test_pool().await;
    let (_server, switch) = toggled_capability(&pool, "flaky", 200).await;
    let health = CapabilityHealth::new(pool.clone());
    let client = HttpMcpClient::new(Duration::from_secs(5));
    let ring = KeyRing::generate("k1");
    assert!(
        store::get(&pool, "flaky").await.unwrap().is_none(),
        "before any probe: no row = unknown"
    );
    for (answer, status, failures, last_error) in [
        (200u16, "healthy", 0, None),
        (503, "degraded", 1, Some("http_503")),
        (503, "degraded", 2, Some("http_503")),
        (503, "unreachable", 3, Some("http_503")),
        (200, "healthy", 0, None),
    ] {
        switch.store(answer, Ordering::SeqCst);
        assert_eq!(
            probe_once(&pool, &health, &client, &ring, &cfg())
                .await
                .unwrap(),
            1
        );
        health.wait_for_writes().await;
        let s = health.snapshot("flaky").unwrap();
        assert_eq!(
            (
                s.status.as_str(),
                s.consecutive_failures,
                s.last_error.as_deref()
            ),
            (status, failures, last_error),
            "memory after {answer}"
        );
        let row = store::get(&pool, "flaky")
            .await
            .unwrap()
            .expect("a row after every one of these transitions");
        assert_eq!(
            (
                row.status.as_str(),
                row.consecutive_failures as u32,
                row.last_error.as_deref()
            ),
            (status, failures, last_error),
            "table after {answer}"
        );
    }
}

#[tokio::test]
async fn a_4xx_probe_is_reachable_and_records_the_code() {
    let (pool, _c) = test_pool().await;
    let (_server, switch) = toggled_capability(&pool, "strict", 401).await;
    let health = CapabilityHealth::new(pool.clone());
    let (client, ring) = (
        HttpMcpClient::new(Duration::from_secs(5)),
        KeyRing::generate("k1"),
    );
    for _ in 0..4 {
        probe_once(&pool, &health, &client, &ring, &cfg())
            .await
            .unwrap();
    }
    health.wait_for_writes().await;
    let row = store::get(&pool, "strict").await.unwrap().unwrap();
    assert_eq!(
        (
            row.status.as_str(),
            row.consecutive_failures,
            row.last_error.as_deref()
        ),
        ("healthy", 0, Some("http_401")),
        "a capability that rejects probe tokens is REACHABLE, never unknown/degraded"
    );
    // Positive control: a real outage on the same capability IS a failure, so the line above is not a broken probe.
    switch.store(503, Ordering::SeqCst);
    probe_once(&pool, &health, &client, &ring, &cfg())
        .await
        .unwrap();
    assert_eq!(health.snapshot("strict").unwrap().status, Status::Degraded);
}

#[tokio::test]
async fn an_unclassified_probe_error_is_a_failure_of_class_error() {
    let (pool, _c) = test_pool().await;
    seed(&pool, "fakey").await;
    let health = CapabilityHealth::new(pool.clone());
    let ring = KeyRing::generate("k1");
    probe_once(
        &pool,
        &health,
        &FakeCapability::unreachable(),
        &ring,
        &cfg(),
    )
    .await
    .unwrap();
    let s = health.snapshot("fakey").unwrap();
    assert_eq!(
        (s.status, s.consecutive_failures, s.last_error.as_deref()),
        (Status::Degraded, 1, Some("error"))
    );
}

#[tokio::test]
async fn a_probe_that_outlasts_its_timeout_is_recorded_as_a_timeout() {
    let (pool, _c) = test_pool().await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
        .mount(&server)
        .await;
    put_capability(&pool, &manifest("slow", &server.uri()))
        .await
        .unwrap();
    let health = CapabilityHealth::new(pool.clone());
    // The client's own timeout (30 s) is far away: it is the PROBER's 300 ms that fires.
    let client = HttpMcpClient::new(Duration::from_secs(30));
    let quick = ProbeConfig {
        timeout: Duration::from_millis(300),
        ..ProbeConfig::default()
    };
    let started = std::time::Instant::now();
    probe_once(&pool, &health, &client, &KeyRing::generate("k1"), &quick)
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(
        health.snapshot("slow").unwrap().last_error.as_deref(),
        Some("timeout")
    );
}

#[tokio::test]
async fn the_probe_sends_exactly_initialize_and_tools_list_with_the_probe_identity() {
    let (pool, _c) = test_pool().await;
    // A LEGACY capability: no workload, no service principal.
    let (server, _switch) = toggled_capability(&pool, "docs", 200).await;
    let health = CapabilityHealth::new(pool.clone());
    let (client, ring) = (
        HttpMcpClient::new(Duration::from_secs(5)),
        KeyRing::generate("k1"),
    );
    probe_once(&pool, &health, &client, &ring, &cfg())
        .await
        .unwrap();
    assert_eq!(
        methods_received(&server).await,
        vec!["initialize", "tools/list"],
        "never tools/call"
    );
    let reqs = server.received_requests().await.unwrap();
    for r in &reqs {
        let bearer = r
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix("Bearer ")
            .unwrap()
            .to_string();
        let c = ring
            .verifying_only()
            .verify_identity(&bearer, "docs")
            .expect("the capability verifies it exactly like any identity token");
        assert_eq!(c.principal, "kubeclaw-probe");
        assert_eq!(c.purpose.as_deref(), Some("probe"));
        assert_eq!(
            (c.channel_instance.as_str(), c.conversation_ref.as_str()),
            ("kubeclaw-probe", "kubeclaw-probe")
        );
        assert!(ring
            .verifying_only()
            .verify_identity(&bearer, "other")
            .is_err());
        assert!(
            r.headers.get("x-kubeclaw-delegation").is_none(),
            "a probe carries no delegation header"
        );
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        let payload: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(bearer.split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap();
        let ttl = payload["exp"].as_i64().unwrap() - chrono::Utc::now().timestamp();
        assert!(
            (1..=11).contains(&ttl),
            "probe token TTL is about 10 s: {ttl}"
        );
    }
    let svc: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE username LIKE 'svc:%'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(svc, 0, "probing touches no service principal");
}

#[tokio::test]
async fn a_deleted_capability_is_never_probed_or_written() {
    let (pool, _c) = test_pool().await;
    let (server, _switch) = toggled_capability(&pool, "gone", 200).await;
    let health = CapabilityHealth::new(pool.clone());
    let (client, ring) = (
        HttpMcpClient::new(Duration::from_secs(5)),
        KeyRing::generate("k1"),
    );
    let epoch = health.epoch("gone");
    assert_eq!(
        probe_once(&pool, &health, &client, &ring, &cfg())
            .await
            .unwrap(),
        1
    );
    health.wait_for_writes().await;
    assert!(
        store::get(&pool, "gone").await.unwrap().is_some(),
        "positive control: it WAS written while registered"
    );
    kubeclaw_store::registry::delete_capability(&pool, "gone")
        .await
        .unwrap();
    health.forget("gone");
    let before = methods_received(&server).await.len();
    assert_eq!(
        probe_once(&pool, &health, &client, &ring, &cfg())
            .await
            .unwrap(),
        0,
        "the list is re-read every tick"
    );
    assert_eq!(
        methods_received(&server).await.len(),
        before,
        "no request to a deleted capability"
    );
    // A probe that was already in flight when the delete landed reports late: the EXISTS guard keeps the table clean.
    health.record("gone", epoch, Observation::Success);
    health.wait_for_writes().await;
    assert!(
        store::get(&pool, "gone").await.unwrap().is_none(),
        "no resurrected row"
    );
}

#[tokio::test]
async fn the_prober_loop_probes_and_stops_on_shutdown() {
    let (pool, _c) = test_pool().await;
    let (server, _switch) = toggled_capability(&pool, "loop", 200).await;
    let health = CapabilityHealth::new(pool.clone());
    let (trigger, shutdown) = kubeclaw_broker::shutdown::Shutdown::channel();
    let fast = ProbeConfig {
        interval: Duration::from_millis(100),
        jitter: 0.0,
        first_tick_max: Duration::ZERO,
        ..cfg()
    };
    let task = tokio::spawn(run_capability_prober(
        pool.clone(),
        health.clone(),
        Arc::new(HttpMcpClient::new(Duration::from_secs(5))),
        KeyRing::generate("k1"),
        fast,
        shutdown,
    ));
    let mut seen = 0;
    for _ in 0..100 {
        seen = methods_received(&server).await.len();
        if seen >= 4 {
            break; // two full probes
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(seen >= 4, "the loop probes on its own: {seen}");
    trigger.fire();
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("the prober stops on shutdown")
        .unwrap();
    health.wait_for_writes().await;
    assert_eq!(health.snapshot("loop").unwrap().status, Status::Healthy);
}
