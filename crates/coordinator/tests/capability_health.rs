//! G6c capability health, integration level (docs/specs/2026-10-08-v2-capability-health.md section 15.2): real Postgres,
//! the real handle, later tasks add the prober, the breaker and the admin routes to this file.
mod common;

use chrono::{DateTime, Utc};
use common::{
    grant_both, grant_role, http_login, insert_channel, insert_user, seed_capability,
    spawn_admin_server_with_health, test_deps, tool, turn_ctx,
};
use kubeclaw_broker::KeyRing;
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use kubeclaw_coordinator::capability::health::{
    system_clock, CapabilityHealth, Clock, Observation, Status,
};
use kubeclaw_coordinator::capability::probe::{probe_once, run_capability_prober, ProbeConfig};
use kubeclaw_coordinator::capability::ErrorClass;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::turn::tools::visible_tool_list;
use kubeclaw_coordinator::turn::TurnContext;
use kubeclaw_coordinator::{run_turn, CallResult, CapabilityClient, FakeCapability, HttpMcpClient};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::capability_health as store;
use kubeclaw_store::registry::{put_capability, CapabilityManifest};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;
use wiremock::{matchers::method, Mock, MockServer, Respond, ResponseTemplate};

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

fn manifest(name: &str, endpoint: &str) -> CapabilityManifest {
    CapabilityManifest {
        upstream: None,
        tools: None,
        approval_tools: Vec::new(),
        parallel_tools: Vec::new(),
        name: name.to_string(),
        image: format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
        endpoint: endpoint.to_string(),
        credentials: vec![],
        user_credentials: Vec::new(),
        hooks: vec![],
        hook_config: Default::default(),
        uses: Default::default(),
        identity_claims: None,
        workload: None,
        tool_timeouts: Default::default(),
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
            // A session id, so the probe has a session to end (asserted in the probe-lifecycle test).
            .insert_header("mcp-session-id", "probe-sess")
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
        // The best-effort session DELETE (no body) races the assertion; it is covered in capability_mcp.rs.
        .filter(|r| r.method == wiremock::http::Method::POST)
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
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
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
    assert!(started.elapsed() < Duration::from_millis(1500));
    assert_eq!(
        health.snapshot("slow").unwrap().last_error.as_deref(),
        Some("timeout")
    );
}

#[tokio::test]
async fn the_probe_sends_exactly_the_lifecycle_and_tools_list_with_the_probe_identity() {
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
        vec!["initialize", "notifications/initialized", "tools/list"],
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
    // The probe ends its session: a best-effort DELETE naming the session id the capability issued (sent from a
    // spawned task, so wait for it). Every POST above carried `Mcp-Session-Id: probe-sess` back to the probe.
    let deleted = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let reqs = server.received_requests().await.unwrap();
            if let Some(d) = reqs
                .iter()
                .find(|r| r.method == wiremock::http::Method::DELETE)
            {
                return d.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the probe never sent a session DELETE");
    assert_eq!(deleted.headers.get("mcp-session-id").unwrap(), "probe-sess");
    assert!(deleted.headers.get("authorization").is_some());
    let session_on_tools_list = server.received_requests().await.unwrap().iter().any(|r| {
        r.method == wiremock::http::Method::POST
            && String::from_utf8_lossy(&r.body).contains("tools/list")
            && r.headers
                .get("mcp-session-id")
                .is_some_and(|v| v == "probe-sess")
    });
    assert!(
        session_on_tools_list,
        "control: the issued session id was echoed on tools/list"
    );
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
    seed(&pool, "loop").await;
    let health = CapabilityHealth::new(pool.clone());
    let fake = Arc::new(FakeCapability::new(vec![tool("search")], HashMap::new()));
    let (trigger, shutdown) = kubeclaw_broker::shutdown::Shutdown::channel();
    let ticking = ProbeConfig {
        interval: Duration::from_secs(30),
        jitter: 0.0,
        first_tick_max: Duration::ZERO,
        ..cfg()
    };
    let task = tokio::spawn(run_capability_prober(
        pool.clone(),
        health.clone(),
        fake.clone(),
        KeyRing::generate("k1"),
        ticking,
        kubeclaw_coordinator::leader::LeaderGate::always(),
        shutdown,
    ));
    // Paused clock (after the real-I/O setup): the 30 s interval costs no wall time, and the tick count is exact.
    tokio::time::pause();
    let probes = |f: &FakeCapability| f.calls().len();
    for _ in 0..2000 {
        if probes(&fake) >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        // A paused clock auto-advances whenever the runtime is idle, including while it waits on the probe's REAL
        // database round-trips (manifest list, health write): without real time passing here the loop burns its whole
        // virtual budget in a few wall-clock milliseconds, before three ticks' worth of I/O can complete (CPU-load
        // dependent, so it only showed under the full file). Give the I/O real time on every step; the runtime is
        // current-thread, and the next park polls the I/O driver.
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        probes(&fake) >= 3,
        "three ticks of 30 s elapsed in virtual time: {}",
        probes(&fake)
    );
    trigger.fire();
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("the prober stops on shutdown")
        .unwrap();
    tokio::time::resume();
    health.wait_for_writes().await;
    assert_eq!(health.snapshot("loop").unwrap().status, Status::Healthy);
}

// ---------- the breaker and the five signals (Task 5) ----------

const TTL: Duration = Duration::from_secs(60);

/// Registers `(name, endpoint)` capabilities, a user granted all of them (grants AND channel ceiling), and a pinned context.
async fn world(
    pool: &PgPool,
    caps: &[(String, String)],
) -> (TurnContext, SqlPolicyEngine, KeyRing) {
    let principal = insert_user(pool, "alice").await;
    insert_channel(pool, "chan").await;
    for (name, endpoint) in caps {
        seed_capability(pool, name, endpoint, &[]).await;
        grant_both(pool, &principal, "chan", &format!("capability:{name}")).await;
    }
    let ctx = turn_ctx(pool, principal, "chan", "thread-1").await;
    (
        ctx,
        SqlPolicyEngine::new(pool.clone()),
        KeyRing::generate("k1"),
    )
}

fn fake_endpoints(names: &[&str]) -> Vec<(String, String)> {
    names
        .iter()
        .map(|n| (n.to_string(), format!("http://{n}.test/mcp")))
        .collect()
}

async fn list_names(
    pool: &PgPool,
    policy: &SqlPolicyEngine,
    ctx: &TurnContext,
    client: &dyn CapabilityClient,
    ring: &KeyRing,
    health: &CapabilityHealth,
) -> Vec<String> {
    let mut names: Vec<String> =
        visible_tool_list(pool, policy, ctx, &[], client, Some(ring), TTL, health)
            .await
            .expect("a capability outage never fails the listing")
            .into_iter()
            .map(|v| v.name)
            .collect();
    names.sort();
    names
}

fn dialled(fake: &FakeCapability) -> Vec<String> {
    let mut e: Vec<String> = fake
        .calls()
        .into_iter()
        .map(|(endpoint, _, _)| endpoint)
        .collect();
    e.sort();
    e.dedup();
    e
}

fn mark_unreachable(health: &CapabilityHealth, name: &str) {
    let e = health.epoch(name);
    for _ in 0..3 {
        health.record(name, e, Observation::Failure(ErrorClass::Timeout, None));
    }
    assert!(health.is_unreachable(name));
}

#[tokio::test]
async fn the_turn_listing_skips_an_unreachable_capability_and_never_dials_it() {
    let (pool, _c) = test_pool().await;
    let (ctx, policy, ring) = world(&pool, &fake_endpoints(&["up", "down"])).await;
    let health = CapabilityHealth::in_memory(system_clock());
    // Positive control: with both healthy/unknown, both are listed and both are dialled.
    let all = FakeCapability::new(vec![tool("search")], HashMap::new());
    assert_eq!(
        list_names(&pool, &policy, &ctx, &all, &ring, &health).await,
        vec!["down__search", "up__search"]
    );
    assert_eq!(
        dialled(&all),
        vec!["http://down.test/mcp", "http://up.test/mcp"]
    );

    mark_unreachable(&health, "down");
    let fresh = FakeCapability::new(vec![tool("search")], HashMap::new());
    let started = std::time::Instant::now();
    assert_eq!(
        list_names(&pool, &policy, &ctx, &fresh, &ring, &health).await,
        vec!["up__search"],
        "its tools are absent"
    );
    assert_eq!(
        dialled(&fresh),
        vec!["http://up.test/mcp"],
        "ZERO requests to the unreachable capability"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "no stall: {:?}",
        started.elapsed()
    );
    // No identity token was minted for it either (SD9): the fake saw exactly one token, for `up`.
    assert_eq!(fresh.calls().len(), 1);
    // `disabled()` never hides anything.
    let off = FakeCapability::new(vec![tool("search")], HashMap::new());
    list_names(
        &pool,
        &policy,
        &ctx,
        &off,
        &ring,
        &CapabilityHealth::disabled(),
    )
    .await;
    assert_eq!(dialled(&off).len(), 2);
}

#[tokio::test]
async fn degraded_and_unknown_capabilities_are_still_dialled() {
    let (pool, _c) = test_pool().await;
    let (ctx, policy, ring) = world(&pool, &fake_endpoints(&["deg", "unk"])).await;
    let health = CapabilityHealth::in_memory(system_clock());
    let e = health.epoch("deg");
    for _ in 0..2 {
        health.record("deg", e, Observation::Failure(ErrorClass::Timeout, None));
    }
    assert_eq!(health.snapshot("deg").unwrap().status, Status::Degraded);
    let fake = FakeCapability::new(vec![tool("search")], HashMap::new());
    assert_eq!(
        list_names(&pool, &policy, &ctx, &fake, &ring, &health).await,
        vec!["deg__search", "unk__search"]
    );
    assert_eq!(dialled(&fake).len(), 2);
}

#[tokio::test]
async fn user_specific_failures_never_hide_a_capability_but_three_503s_do() {
    let (pool, _c) = test_pool().await;
    // A real wiremock capability behind the real HttpMcpClient: the whole path from the wire to the breaker.
    let server = MockServer::start().await;
    let switch = Arc::new(AtomicU16::new(200));
    Mock::given(method("POST"))
        .respond_with(Toggle(switch.clone()))
        .mount(&server)
        .await;
    let (ctx, policy, ring) = world(&pool, &[("live".to_string(), server.uri())]).await;
    let client = HttpMcpClient::new(Duration::from_secs(5));
    let health = CapabilityHealth::in_memory(system_clock());
    assert_eq!(
        list_names(&pool, &policy, &ctx, &client, &ring, &health).await,
        vec!["live__search"]
    );
    let baseline = health.snapshot("live").unwrap();
    assert_eq!(baseline.status, Status::Healthy);

    switch.store(403, Ordering::SeqCst);
    for _ in 0..10 {
        assert!(list_names(&pool, &policy, &ctx, &client, &ring, &health)
            .await
            .is_empty());
    }
    assert_eq!(
        health.snapshot("live").unwrap(),
        baseline,
        "ten user-specific 403s changed NOTHING, not even last_checked_at"
    );

    switch.store(503, Ordering::SeqCst);
    list_names(&pool, &policy, &ctx, &client, &ring, &health).await;
    assert_eq!(health.snapshot("live").unwrap().status, Status::Degraded);
    list_names(&pool, &policy, &ctx, &client, &ring, &health).await;
    list_names(&pool, &policy, &ctx, &client, &ring, &health).await;
    assert!(
        health.is_unreachable("live"),
        "clarification (c): three failed turns hide it"
    );

    let before = server.received_requests().await.unwrap().len();
    let started = std::time::Instant::now();
    assert!(list_names(&pool, &policy, &ctx, &client, &ring, &health)
        .await
        .is_empty());
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        before,
        "the 4th turn made ZERO requests to it"
    );
    assert!(started.elapsed() < Duration::from_secs(2));

    // Recovery is the prober's job: one successful probe and the next turn lists it again.
    switch.store(200, Ordering::SeqCst);
    probe_once(&pool, &health, &client, &ring, &ProbeConfig::default())
        .await
        .unwrap();
    assert_eq!(
        list_names(&pool, &policy, &ctx, &client, &ring, &health).await,
        vec!["live__search"]
    );
}

/// Hangs forever for an endpoint containing "black", lists one tool for everything else.
struct BlackHole;
#[async_trait::async_trait]
impl CapabilityClient for BlackHole {
    async fn list_tools(
        &self,
        endpoint: &str,
        _token: &str,
    ) -> anyhow::Result<Vec<kubeclaw_coordinator::McpTool>> {
        if endpoint.contains("black") {
            std::future::pending::<()>().await;
        }
        Ok(vec![tool("search")])
    }
    async fn call_tool(
        &self,
        _e: &str,
        _t: &str,
        _tool: &str,
        _a: Value,
        _d: Option<&str>,
        _c: &kubeclaw_coordinator::CallContext,
    ) -> anyhow::Result<CallResult> {
        anyhow::bail!("not scripted")
    }
}

/// The listing budget is a `const` (10 s), so this test really waits it out once; everything else in this file is fast.
#[tokio::test]
async fn a_listing_budget_overrun_marks_the_unfinished_capability_as_timed_out() {
    let (pool, _c) = test_pool().await;
    let (ctx, policy, ring) = world(&pool, &fake_endpoints(&["fast", "black"])).await;
    let health = CapabilityHealth::in_memory(system_clock());
    let names = tokio::time::timeout(
        Duration::from_secs(30),
        list_names(&pool, &policy, &ctx, &BlackHole, &ring, &health),
    )
    .await
    .expect("the budget bounds the phase");
    assert!(
        names.is_empty(),
        "unchanged behaviour: an overrun drops ALL capability tools for that turn"
    );
    assert_eq!(
        health.snapshot("fast").map(|s| s.status),
        Some(Status::Healthy),
        "the one that finished is credited with its success"
    );
    assert_eq!(
        health
            .snapshot("black")
            .map(|s| (s.status, s.consecutive_failures, s.last_error.clone())),
        Some((Status::Degraded, 1, Some("timeout".to_string()))),
        "the one that did not finish is blamed, not its sibling"
    );
    // Once the black hole is hidden, the sibling is no longer starved by the all-or-nothing budget.
    mark_unreachable(&health, "black");
    let started = std::time::Instant::now();
    assert_eq!(
        list_names(&pool, &policy, &ctx, &BlackHole, &ring, &health).await,
        vec!["fast__search"]
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

fn script_tool_call_then_done() -> FakeLlm {
    FakeLlm::scripted(vec![
        common::tool_call("call-1", "rag__search", json!({"q": "x"})),
        vec![
            StreamEvent::TextDelta("done".to_string()),
            StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ],
    ])
}

#[tokio::test]
async fn a_turn_tool_call_feeds_the_state_machine_and_a_user_error_does_not() {
    let (pool, _c) = test_pool().await;
    let (ctx0, _policy, ring) = world(&pool, &fake_endpoints(&["rag"])).await;
    let principal = ctx0.principal;
    let health = CapabilityHealth::in_memory(system_clock());
    let mut results = HashMap::new();
    results.insert(
        "search".to_string(),
        CallResult {
            content: json!([{"type": "text", "text": "found"}]),
            is_error: false,
            structured_content: None,
        },
    );
    let fake = Arc::new(FakeCapability::new(vec![tool("search")], results));
    let run = |llm: FakeLlm| {
        let mut deps = test_deps(pool.clone());
        deps.keyring = Some(ring.clone());
        deps.capabilities = fake.clone();
        deps.llm = Arc::new(llm);
        deps.health = health.clone();
        let pool = pool.clone();
        async move {
            let ctx = turn_ctx(&pool, principal, "chan", "thread-1").await;
            tokio::time::timeout(
                Duration::from_secs(10),
                run_turn(&deps, ctx, Some("hi".to_string()), Vec::new()),
            )
            .await
            .expect("no hang")
            .expect("a capability outage never fails the turn");
        }
    };
    // 1. a pre-response failure on the call itself (connect refused): the listing succeeded (healthy), the call failed.
    fake.set_call_error(Some((ErrorClass::ConnectRefused, None)));
    run(script_tool_call_then_done()).await;
    let s = health.snapshot("rag").unwrap();
    assert_eq!(
        (s.status, s.consecutive_failures, s.last_error.as_deref()),
        (Status::Degraded, 1, Some("connect_refused"))
    );
    // 2. a user-specific failure (403): the listing heals it, the 403 itself changes nothing.
    fake.set_call_error(Some((ErrorClass::Http4xx, Some(403))));
    run(script_tool_call_then_done()).await;
    let s = health.snapshot("rag").unwrap();
    assert_eq!(
        (s.status, s.consecutive_failures),
        (Status::Healthy, 0),
        "a 403 on a call is not evidence of an outage"
    );
}

/// N1 step 8 on the turn path: three failed calls make the capability unreachable mid-turn; the fourth call is neither minted for
/// nor dialled, and is audited `capability_unavailable`.
#[tokio::test]
async fn a_capability_that_becomes_unreachable_mid_turn_is_not_dialled() {
    let (pool, _c) = test_pool().await;
    let (ctx0, _policy, ring) = world(&pool, &fake_endpoints(&["rag"])).await;
    let principal = ctx0.principal;
    let health = CapabilityHealth::in_memory(system_clock());
    let fake = Arc::new(FakeCapability::new(vec![tool("search")], HashMap::new()));
    fake.set_call_error(Some((ErrorClass::ConnectRefused, None)));
    let mut script: Vec<Vec<StreamEvent>> = (1..=4)
        .map(|i| common::tool_call(&format!("call-{i}"), "rag__search", json!({"q": "x"})))
        .collect();
    script.push(vec![
        StreamEvent::TextDelta("done".to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]);
    let mut deps = test_deps(pool.clone());
    deps.keyring = Some(ring.clone());
    deps.capabilities = fake.clone();
    deps.llm = Arc::new(FakeLlm::scripted(script));
    deps.health = health.clone();
    let sink = Arc::new(common::RecordingSink::default());
    deps.outbound = sink.clone();
    let ctx = turn_ctx(&pool, principal, "chan", "thread-1").await;
    tokio::time::timeout(
        Duration::from_secs(10),
        run_turn(&deps, ctx, Some("hi".to_string()), Vec::new()),
    )
    .await
    .expect("no hang")
    .expect("a capability outage never fails the turn");
    assert!(health.is_unreachable("rag"), "three failed calls hide it");
    let dials = fake
        .calls()
        .iter()
        .filter(|(_, _, t)| t == "search")
        .count();
    assert_eq!(dials, 3, "the fourth call was refused before the dial");
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&pool, "chan", "thread-1")
        .await
        .unwrap();
    let blocks: Vec<Value> = kubeclaw_store::conversation::load_context(&pool, conv)
        .await
        .unwrap()
        .messages
        .iter()
        .filter(|m| matches!(m.role, kubeclaw_store::conversation::Role::Tool))
        .flat_map(|m| m.content.as_array().cloned().unwrap_or_default())
        .collect();
    let codes: Vec<String> = sink
        .last_end()
        .rich
        .tool_failures
        .iter()
        .map(|f| f.code.clone())
        .collect();
    assert_eq!(
        codes.last().map(String::as_str),
        Some("capability_unavailable"),
        "typed failure on the refused call: {codes:?}"
    );
    let fourth = blocks.last().expect("a stored tool result").to_string();
    assert!(
        fourth.contains("capability tool rag__search could not be called: capability unavailable"),
        "{fourth}"
    );
    assert!(
        !fourth.contains("rag.acme") && !fourth.contains("http://"),
        "no endpoint in the model text: {fourth}"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE reason = 'capability_unavailable' AND principal = $1")
        .bind(principal.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1, "audited capability_unavailable");
}

#[tokio::test]
async fn a_failing_hook_counts_toward_the_state_machine_and_still_fails_open() {
    let (pool, _c) = test_pool().await;
    let principal = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan").await;
    seed_capability(
        &pool,
        "rag",
        "http://rag.test/mcp",
        &["kubeclaw/on_turn_pre"],
    )
    .await;
    grant_both(&pool, &principal, "chan", "capability:rag").await;
    let health = CapabilityHealth::in_memory(system_clock());
    let fake = Arc::new(FakeCapability::new(vec![tool("search")], HashMap::new()));
    fake.set_call_error(Some((ErrorClass::ConnectRefused, None))); // only the hook is a call here
    let mut deps = test_deps(pool.clone());
    deps.keyring = Some(KeyRing::generate("k1"));
    deps.capabilities = fake.clone();
    deps.health = health.clone();
    let ctx = turn_ctx(&pool, principal, "chan", "thread-1").await;
    run_turn(&deps, ctx, Some("hi".to_string()), Vec::new())
        .await
        .expect("a fail-open hook never fails the turn");
    assert!(
        fake.calls()
            .iter()
            .any(|(_, _, t)| t == "kubeclaw/on_turn_pre"),
        "the hook WAS called"
    );
    let s = health.snapshot("rag").unwrap();
    assert_eq!(
        (s.status, s.consecutive_failures, s.last_error.as_deref()),
        (Status::Degraded, 1, Some("connect_refused")),
        "listing success, then the hook's refused connection"
    );
}

// ---------- the gateway's /mcp paths ----------

struct Gw {
    addr: std::net::SocketAddr,
    pool: PgPool,
    token: String,
    _c: kubeclaw_test_support::Guard,
}

/// A service principal `svc:summarise` (capability `summarise`, `uses.capabilities = up, down`) with `capability:up` and
/// `capability:down` granted, a gateway whose capability client is `fake` and whose health handle is `health`.
async fn gateway(fake: Arc<FakeCapability>, health: CapabilityHealth) -> Gw {
    let (pool, c) = test_pool().await;
    let ring = KeyRing::generate("k1");
    let svc: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind) VALUES ('svc:summarise', 'service') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    for (name, uses) in [
        (
            "summarise",
            json!({"llm": false, "capabilities": ["up", "down"]}),
        ),
        ("up", json!({})),
        ("down", json!({})),
    ] {
        sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ($1, $2, $3, '{}', '{}', $4)")
            .bind(name).bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64))).bind(format!("http://{name}:8080/mcp")).bind(&uses)
            .execute(&pool).await.unwrap();
    }
    for y in ["up", "down"] {
        grant_role(
            &pool,
            "user",
            &svc.to_string(),
            "invoke",
            &format!("capability:{y}"),
        )
        .await;
    }
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        Arc::new(LiveTurns::default()),
        GatewayConfig::from_lookup(|_| None).unwrap(),
        "http://127.0.0.1:1",
    )
    .unwrap()
    .with_capabilities(fake)
    .with_health(health);
    state.set_output_rules(kubeclaw_coordinator::output_rules::OutputRules::empty());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let claims = DelegationClaims {
        tree: None,
        cid: None,
        agent_run: None,
        guard_hops: None,
        sub: svc.to_string(),
        via: "capability:summarise".into(),
        mode: DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: Some(0),
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    let token = ring
        .mint_delegation(&claims, Duration::from_secs(120))
        .unwrap();
    Gw {
        addr,
        pool,
        token,
        _c: c,
    }
}

async fn rpc(gw: &Gw, method: &str, params: Value) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{}/mcp", gw.addr))
        .header("x-kubeclaw-delegation", &gw.token)
        .json(&json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}))
        .send()
        .await
        .unwrap();
    (
        resp.status().as_u16(),
        resp.json::<Value>().await.unwrap_or(Value::Null),
    )
}

fn listed(v: &Value) -> Vec<String> {
    let mut n: Vec<String> = v["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    n.sort();
    n
}

async fn allow_rows(pool: &PgPool, resource: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND verdict = 'allow' AND via = 'capability:summarise'")
        .bind(resource).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn the_mcp_listing_skips_an_unreachable_capability_but_still_audits_the_decision() {
    let fake = Arc::new(FakeCapability::new(vec![tool("search")], HashMap::new()));
    let health = CapabilityHealth::in_memory(system_clock());
    let gw = gateway(fake.clone(), health.clone()).await;
    let (s, v) = rpc(&gw, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        listed(&v),
        vec!["down__search", "up__search"],
        "positive control: both healthy/unknown"
    );
    assert_eq!(allow_rows(&gw.pool, "capability:down").await, 1);
    let before = fake
        .calls()
        .iter()
        .filter(|(e, _, _)| e.contains("down"))
        .count();
    assert_eq!(before, 1);

    mark_unreachable(&health, "down");
    let (s, v) = rpc(&gw, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        listed(&v),
        vec!["up__search"],
        "the unreachable capability is skipped, its sibling still listed"
    );
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|(e, _, _)| e.contains("down"))
            .count(),
        before,
        "ZERO new dials of it"
    );
    assert_eq!(
        allow_rows(&gw.pool, "capability:down").await,
        2,
        "the audited decision still ran: audit rows are unchanged"
    );
}

#[tokio::test]
async fn an_mcp_tool_call_is_not_gated_feeds_the_machine_and_a_success_heals() {
    let mut results = HashMap::new();
    results.insert(
        "search".to_string(),
        CallResult {
            content: json!([{"type": "text", "text": "ok"}]),
            is_error: false,
            structured_content: None,
        },
    );
    let fake = Arc::new(FakeCapability::new(vec![tool("search")], results));
    let health = CapabilityHealth::in_memory(system_clock());
    let gw = gateway(fake.clone(), health.clone()).await;
    mark_unreachable(&health, "down");
    let call = |name: &str| rpc(&gw, "tools/call", json!({"name": name, "arguments": {}}));
    // N1 step 8 (C2): a call to an unreachable capability is refused, not dialled ...
    let (s, v) = call("down__search").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], true);
    assert_eq!(v["result"]["content"][0]["text"], "capability unavailable");
    assert!(
        fake.calls().iter().all(|(_, _, t)| t != "search"),
        "never dialled"
    );
    assert!(health.is_unreachable("down"), "a refusal records nothing");
    // ... until the prober (or any success) heals it; then the call is dialled again.
    health.record("down", health.epoch("down"), Observation::Success);
    let (s, v) = call("down__search").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], false);
    assert_eq!(health.snapshot("down").unwrap().status, Status::Healthy);
    // A transport failure counts; a user-specific one does not.
    fake.set_call_error(Some((ErrorClass::Http4xx, Some(403))));
    let (_, v) = call("down__search").await;
    assert_eq!(v["result"]["isError"], true);
    assert_eq!(
        health.snapshot("down").unwrap().status,
        Status::Healthy,
        "a 403 is not an outage"
    );
    fake.set_call_error(Some((ErrorClass::ConnectRefused, None)));
    let (_, v) = call("down__search").await;
    assert_eq!(
        v["result"]["isError"], true,
        "the unchanged generic `capability call failed` result"
    );
    let s = health.snapshot("down").unwrap();
    assert_eq!((s.status, s.consecutive_failures), (Status::Degraded, 1));
}

#[tokio::test]
async fn an_mcp_tool_call_that_the_capability_answers_with_a_failure_never_hides_it_but_a_refused_connection_does(
) {
    let fake = Arc::new(FakeCapability::new(vec![tool("search")], HashMap::new()));
    let health = CapabilityHealth::in_memory(system_clock());
    let gw = gateway(fake.clone(), health.clone()).await;
    let call = || {
        rpc(
            &gw,
            "tools/call",
            json!({"name": "down__search", "arguments": {"q": "poison"}}),
        )
    };
    // Argument-dependent failures (the capability ANSWERED 500 / garbage / hung up on a timeout): ignored (Correction C4).
    for (class, status) in [
        (ErrorClass::Http5xx, Some(500)),
        (ErrorClass::InvalidResponse, None),
        (ErrorClass::Timeout, None),
    ] {
        fake.set_call_error(Some((class, status)));
        for _ in 0..3 {
            let (_, v) = call().await;
            assert_eq!(v["result"]["isError"], true);
        }
    }
    assert!(!health.is_unreachable("down"));
    assert!(
        health
            .snapshot("down")
            .is_none_or(|s| s.consecutive_failures == 0),
        "nine answered failures counted for nothing: {:?}",
        health.snapshot("down")
    );
    let (_, v) = rpc(&gw, "tools/list", json!({})).await;
    assert_eq!(
        listed(&v),
        vec!["down__search", "up__search"],
        "still listed"
    );
    // Positive control: the same number of failures before the capability answers DOES hide it.
    fake.set_call_error(Some((ErrorClass::ConnectRefused, None)));
    for _ in 0..3 {
        call().await;
    }
    assert!(health.is_unreachable("down"));
    let (_, v) = rpc(&gw, "tools/list", json!({})).await;
    assert_eq!(listed(&v), vec!["up__search"]);
}

#[tokio::test]
async fn three_turn_tool_calls_answered_500_leave_the_capability_healthy_and_three_refused_connections_hide_it(
) {
    let (pool, _c) = test_pool().await;
    let (ctx0, _policy, ring) = world(&pool, &fake_endpoints(&["rag"])).await;
    let principal = ctx0.principal;
    let health = CapabilityHealth::in_memory(system_clock());
    let fake = Arc::new(FakeCapability::new(vec![tool("search")], HashMap::new()));
    let three_calls = || {
        FakeLlm::scripted(vec![
            common::tool_call("c1", "rag__search", json!({"q": "x"})),
            common::tool_call("c2", "rag__search", json!({"q": "x"})),
            common::tool_call("c3", "rag__search", json!({"q": "x"})),
            common::done(),
        ])
    };
    let run = |llm: FakeLlm| {
        let mut deps = test_deps(pool.clone());
        deps.keyring = Some(ring.clone());
        deps.capabilities = fake.clone();
        deps.llm = Arc::new(llm);
        deps.health = health.clone();
        let pool = pool.clone();
        async move {
            let ctx = turn_ctx(&pool, principal, "chan", "thread-1").await;
            tokio::time::timeout(
                Duration::from_secs(10),
                run_turn(&deps, ctx, Some("hi".to_string()), Vec::new()),
            )
            .await
            .expect("no hang")
            .expect("a capability outage never fails the turn");
        }
    };
    fake.set_call_error(Some((ErrorClass::Http5xx, Some(500))));
    run(three_calls()).await;
    let s = health.snapshot("rag").unwrap();
    assert_eq!(
        (s.status, s.consecutive_failures),
        (Status::Healthy, 0),
        "three 500s to user-chosen arguments are not evidence of an outage"
    );
    // Its tools stay listed.
    let policy = SqlPolicyEngine::new(pool.clone());
    let ctx = turn_ctx(&pool, principal, "chan", "thread-1").await;
    let names = list_names(&pool, &policy, &ctx, fake.as_ref(), &ring, &health).await;
    assert_eq!(names, vec!["rag__search"]);
    // Positive control: three connection failures in the same turn hide it.
    fake.set_call_error(Some((ErrorClass::ConnectRefused, None)));
    run(three_calls()).await;
    assert!(health.is_unreachable("rag"));
}

fn is_error_results() -> HashMap<String, CallResult> {
    let mut results = HashMap::new();
    results.insert(
        "search".to_string(),
        CallResult {
            content: json!([{"type": "text", "text": "bad arguments"}]),
            is_error: true,
            structured_content: None,
        },
    );
    results
}

#[tokio::test]
async fn an_mcp_tools_list_records_its_outcome_and_dials_a_degraded_capability() {
    let fake = Arc::new(FakeCapability::new(vec![tool("search")], HashMap::new()));
    let health = CapabilityHealth::in_memory(system_clock());
    let gw = gateway(fake.clone(), health.clone()).await;
    // Site 4: a failed listing counts against EVERY capability it dialled ...
    fake.set_list_error(Some((ErrorClass::ConnectRefused, None)));
    rpc(&gw, "tools/list", json!({})).await;
    for y in ["up", "down"] {
        assert_eq!(
            health
                .snapshot(y)
                .map(|s| (s.status, s.consecutive_failures, s.last_error)),
            Some((Status::Degraded, 1, Some("connect_refused".to_string()))),
            "{y}"
        );
    }
    // ... a degraded (not unreachable) capability is still dialled and still listed once it answers ...
    fake.set_list_error(None);
    // Wait out LISTING_FAILURE_TTL (D2's 2 s failure memo): until it lapses the failed listings are answered from the memo, not dialled.
    tokio::time::sleep(Duration::from_millis(2100)).await;
    let dials_before = fake.calls().len();
    let (_, v) = rpc(&gw, "tools/list", json!({})).await;
    assert_eq!(listed(&v), vec!["down__search", "up__search"]);
    assert_eq!(fake.calls().len(), dials_before + 2, "both were dialled");
    // ... and the success heals both.
    for y in ["up", "down"] {
        assert_eq!(
            health
                .snapshot(y)
                .map(|s| (s.status, s.consecutive_failures)),
            Some((Status::Healthy, 0)),
            "{y}"
        );
    }
}

#[tokio::test]
async fn an_mcp_tool_result_with_is_error_is_a_success_signal() {
    let fake = Arc::new(FakeCapability::new(
        vec![tool("search")],
        is_error_results(),
    ));
    let health = CapabilityHealth::in_memory(system_clock());
    let gw = gateway(fake.clone(), health.clone()).await;
    let e = health.epoch("down");
    health.record(
        "down",
        e,
        Observation::Failure(ErrorClass::ConnectRefused, None),
    );
    assert_eq!(health.snapshot("down").unwrap().status, Status::Degraded);
    let (_, v) = rpc(
        &gw,
        "tools/call",
        json!({"name": "down__search", "arguments": {}}),
    )
    .await;
    assert_eq!(v["result"]["isError"], true, "the capability said isError");
    assert_eq!(
        health
            .snapshot("down")
            .map(|s| (s.status, s.consecutive_failures)),
        Some((Status::Healthy, 0)),
        "it ANSWERED: the server is up (site 5)"
    );
}

#[tokio::test]
async fn a_turn_tool_result_with_is_error_is_a_success_signal() {
    let (pool, _c) = test_pool().await;
    let (ctx0, _policy, ring) = world(&pool, &fake_endpoints(&["rag"])).await;
    let health = CapabilityHealth::in_memory(system_clock());
    let e = health.epoch("rag");
    health.record(
        "rag",
        e,
        Observation::Failure(ErrorClass::ConnectRefused, None),
    );
    let fake = Arc::new(FakeCapability::new(
        vec![tool("search")],
        is_error_results(),
    ));
    let mut deps = test_deps(pool.clone());
    deps.keyring = Some(ring.clone());
    deps.capabilities = fake.clone();
    deps.llm = Arc::new(script_tool_call_then_done());
    deps.health = health.clone();
    let ctx = turn_ctx(&pool, ctx0.principal, "chan", "thread-1").await;
    run_turn(&deps, ctx, Some("hi".to_string()), Vec::new())
        .await
        .unwrap();
    assert!(
        fake.calls().iter().any(|(_, _, t)| t == "search"),
        "the tool WAS called (site 2)"
    );
    assert_eq!(
        health
            .snapshot("rag")
            .map(|s| (s.status, s.consecutive_failures, s.last_error)),
        Some((Status::Healthy, 0, None)),
        "an isError result is not a failure of the server"
    );
}

// ---------- admin surface (Task 6) ----------

struct Admin {
    addr: std::net::SocketAddr,
    token: String,
    pool: PgPool,
    health: CapabilityHealth,
    client: reqwest::Client,
    _g: kubeclaw_test_support::Guard,
}

const PW: &str = "admin password 123";

async fn admin(grant: &str) -> Admin {
    let (pool, g) = test_pool().await;
    let health = CapabilityHealth::new(pool.clone());
    let addr = spawn_admin_server_with_health(pool.clone(), health.clone()).await;
    let hash = kubeclaw_store::rbac::hash_password(PW).unwrap();
    let id: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, status, password_hash) VALUES ('admin', 'active', $1) RETURNING id"#)
        .bind(&hash).fetch_one(&pool).await.unwrap();
    grant_role(&pool, "user", &id.to_string(), "admin", grant).await;
    let token = http_login(addr, "admin", PW).await;
    Admin {
        addr,
        token,
        pool,
        health,
        client: reqwest::Client::new(),
        _g: g,
    }
}

fn cap_body(name: &str, endpoint: &str, workload: Option<(&str, &str)>) -> Value {
    let mut m = json!({"name": name, "image": format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
                       "endpoint": endpoint, "credentials": [], "hooks": []});
    if let Some((namespace, service_account)) = workload {
        m["workload"] = json!({"namespace": namespace, "service_account": service_account});
    }
    m
}

impl Admin {
    async fn put(&self, body: &Value) -> u16 {
        self.client
            .put(format!(
                "http://{}/admin/registry/capabilities/{}",
                self.addr,
                body["name"].as_str().unwrap()
            ))
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }
    async fn get(&self, path: &str) -> (u16, Value) {
        let r = self
            .client
            .get(format!(
                "http://{}/admin/registry/capabilities{path}",
                self.addr
            ))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
    async fn delete(&self, name: &str) -> u16 {
        self.client
            .delete(format!(
                "http://{}/admin/registry/capabilities/{name}",
                self.addr
            ))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }
    async fn make_unreachable(&self, name: &str) {
        let e = self.health.epoch(name);
        for _ in 0..3 {
            self.health.record(
                name,
                e,
                Observation::Failure(ErrorClass::Http5xx, Some(503)),
            );
        }
        self.health.wait_for_writes().await;
    }
}

#[tokio::test]
async fn admin_get_and_list_show_health_with_the_manifest_members_unchanged() {
    let a = admin("admin:capabilities").await;
    let probed = cap_body(
        "probed",
        "http://probed.acme.svc.cluster.local:8080/mcp",
        None,
    );
    let fresh = cap_body(
        "fresh",
        "http://fresh.acme.svc.cluster.local:8080/mcp",
        None,
    );
    assert_eq!(a.put(&probed).await, 201);
    assert_eq!(a.put(&fresh).await, 201);
    a.make_unreachable("probed").await;

    let (s, one) = a.get("/probed").await;
    assert_eq!(s, 200, "{one}");
    let h = &one["health"];
    assert_eq!(
        (
            h["status"].as_str(),
            h["consecutive_failures"].as_i64(),
            h["last_error"].as_str()
        ),
        (Some("unreachable"), Some(3), Some("http_503"))
    );
    assert!(h["last_ok_at"].is_null(), "never healthy");
    let checked = h["last_checked_at"].as_str().expect("an RFC 3339 string");
    assert!(
        checked.ends_with('Z') && chrono::DateTime::parse_from_rfc3339(checked).is_ok(),
        "{checked}"
    );
    // The manifest members are exactly what the PUT stored (health is the ONLY addition).
    for key in ["name", "image", "endpoint", "credentials", "hooks"] {
        assert_eq!(one[key], probed[key], "{key}");
    }
    let mut without_health = one.as_object().unwrap().clone();
    without_health.remove("health");
    assert!(
        without_health.keys().all(|k| [
            "name",
            "image",
            "endpoint",
            "credentials",
            "hooks",
            "uses",
            "approval_tools",
            "parallel_tools"
        ]
        .contains(&k.as_str())),
        "{without_health:?}"
    );

    // A capability that was never probed is the all-unknown object.
    let (_, fresh_view) = a.get("/fresh").await;
    assert_eq!(
        fresh_view["health"],
        json!({"status": "unknown", "consecutive_failures": 0, "last_ok_at": null, "last_checked_at": null, "last_error": null})
    );

    // The list carries one health object per entry, joined by name.
    let (s, list) = a.get("").await;
    assert_eq!(s, 200);
    let by_name: HashMap<&str, &Value> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["name"].as_str().unwrap(), e))
        .collect();
    assert_eq!(by_name["probed"]["health"]["status"], "unreachable");
    assert_eq!(by_name["fresh"]["health"]["status"], "unknown");
    assert_eq!(a.get("/ghost").await.0, 404, "unchanged");
}

#[tokio::test]
async fn health_is_visible_only_with_the_existing_capabilities_grant() {
    let a = admin("admin:tools").await; // a different kind's grant
    assert_eq!(a.get("").await.0, 403);
    assert_eq!(a.get("/anything").await.0, 403);
    // Positive control: the right grant reads it (a fresh deployment, so seed the grant on a new admin).
    let ok = admin("admin:capabilities").await;
    assert_eq!(ok.get("").await.0, 200);
}

#[tokio::test]
async fn an_identical_reput_does_not_reset_health_but_an_endpoint_or_workload_change_does() {
    let a = admin("admin:*").await;
    let docs = cap_body(
        "docs_index",
        "http://docs-index.acme-docs.svc.cluster.local:8080/mcp",
        Some(("acme-docs", "docs-index")),
    );
    assert_eq!(a.put(&docs).await, 201);
    a.make_unreachable("docs_index").await;
    assert!(a.health.is_unreachable("docs_index"));

    assert_eq!(a.put(&docs).await, 200, "identical re-PUT");
    assert!(
        a.health.is_unreachable("docs_index"),
        "memory survives an identical re-PUT"
    );
    assert!(
        store::get(&a.pool, "docs_index").await.unwrap().is_some(),
        "and so does the row"
    );

    let old_epoch = a.health.epoch("docs_index");
    let moved = cap_body(
        "docs_index",
        "http://docs-index-v2.acme-docs.svc.cluster.local:8080/mcp",
        Some(("acme-docs", "docs-index")),
    );
    assert_eq!(a.put(&moved).await, 200);
    assert_eq!(
        a.health.snapshot("docs_index").unwrap().status,
        Status::Unknown,
        "endpoint change: memory reset"
    );
    assert!(
        a.health.epoch("docs_index") > old_epoch,
        "the epoch was bumped"
    );
    assert!(
        store::get(&a.pool, "docs_index").await.unwrap().is_none(),
        "and the row is gone"
    );
    // An in-flight observation of the OLD endpoint reports late: dropped.
    for _ in 0..3 {
        a.health.record(
            "docs_index",
            old_epoch,
            Observation::Failure(ErrorClass::ConnectRefused, None),
        );
    }
    assert!(
        !a.health.is_unreachable("docs_index"),
        "a stale-epoch observation cannot poison the new registration"
    );

    // A workload-only change resets too.
    a.make_unreachable("docs_index").await;
    let rebound = cap_body(
        "docs_index",
        "http://docs-index-v2.acme-docs.svc.cluster.local:8080/mcp",
        Some(("acme-docs", "docs-index-2")),
    );
    assert_eq!(a.put(&rebound).await, 200);
    assert_eq!(
        a.health.snapshot("docs_index").unwrap().status,
        Status::Unknown,
        "workload-only change: reset"
    );
}

#[tokio::test]
async fn a_created_put_clears_a_stale_memory_entry_and_delete_forgets_and_cascades() {
    let a = admin("admin:capabilities").await;
    // Stale memory for a name that is about to be (re-)registered.
    let e = a.health.epoch("late");
    for _ in 0..3 {
        a.health
            .record("late", e, Observation::Failure(ErrorClass::Timeout, None));
    }
    assert!(a.health.is_unreachable("late"));
    let late = cap_body("late", "http://late.acme.svc.cluster.local:8080/mcp", None);
    assert_eq!(a.put(&late).await, 201);
    assert_eq!(
        a.health.snapshot("late").unwrap().status,
        Status::Unknown,
        "Created resets any stale entry"
    );

    a.make_unreachable("late").await;
    assert!(store::get(&a.pool, "late").await.unwrap().is_some());
    assert_eq!(a.delete("late").await, 204);
    assert_eq!(
        a.health.snapshot("late"),
        None,
        "forget dropped the memory entry"
    );
    assert!(
        store::get(&a.pool, "late").await.unwrap().is_none(),
        "ON DELETE CASCADE removed the row"
    );
}

#[tokio::test]
async fn last_error_never_leaks_the_endpoint_userinfo_or_query_token() {
    let a = admin("admin:capabilities").await;
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let leaky = cap_body(
        "leaky",
        &format!("http://user:s3cret@127.0.0.1:{port}/mcp?token=abc"),
        None,
    );
    assert_eq!(a.put(&leaky).await, 201);
    let client = HttpMcpClient::new(Duration::from_secs(5));
    for _ in 0..3 {
        probe_once(
            &a.pool,
            &a.health,
            &client,
            &KeyRing::generate("k1"),
            &ProbeConfig::default(),
        )
        .await
        .unwrap();
    }
    a.health.wait_for_writes().await;
    let row = store::get(&a.pool, "leaky").await.unwrap().unwrap();
    let (_, view) = a.get("/leaky").await;
    let served = view["health"].to_string();
    for haystack in [format!("{row:?}"), served.clone()] {
        for secret in ["s3cret", "abc", "127.0.0.1", &port.to_string(), "user:"] {
            assert!(
                !haystack.contains(secret),
                "{secret:?} leaked into {haystack}"
            );
        }
    }
    assert_eq!(view["health"]["last_error"], "connect_refused");
    assert_eq!(view["health"]["status"], "unreachable");
}

#[tokio::test]
async fn two_replicas_health_writes_converge_on_the_later_arrival() {
    let (pool, _c) = test_pool().await;
    seed(&pool, "docs").await;
    seed(&pool, "calm").await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let ha =
        CapabilityHealth::new_with_clock(pool.clone(), ManualClock::new().clock()).with_writer(a);
    let hb =
        CapabilityHealth::new_with_clock(pool.clone(), ManualClock::new().clock()).with_writer(b);
    // "docs": A (seq 3, unreachable) writes first, B (seq 1, healthy) afterwards: B's arrival wins although its seq is lower.
    let e = ha.epoch("docs");
    for _ in 0..3 {
        ha.record("docs", e, fail503());
    }
    ha.wait_for_writes().await;
    hb.record("docs", hb.epoch("docs"), Observation::Success);
    hb.wait_for_writes().await;
    let row = store::get(&pool, "docs").await.unwrap().unwrap();
    assert_eq!(
        (row.status.as_str(), row.writer, row.seq),
        ("healthy", Some(b), 1)
    );
    // "calm", the other order: B (healthy) first, then A's three failures.
    hb.record("calm", hb.epoch("calm"), Observation::Success);
    hb.wait_for_writes().await;
    let e = ha.epoch("calm");
    for _ in 0..3 {
        ha.record("calm", e, fail503());
    }
    ha.wait_for_writes().await;
    let row = store::get(&pool, "calm").await.unwrap().unwrap();
    assert_eq!((row.status.as_str(), row.writer), ("unreachable", Some(a)));
}
