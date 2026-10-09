//! G6c capability health, integration level (docs/specs/2026-10-08-v2-capability-health.md section 15.2): real Postgres,
//! the real handle, later tasks add the prober, the breaker and the admin routes to this file.
use chrono::{DateTime, Utc};
use kubeclaw_coordinator::capability::health::{CapabilityHealth, Clock, Observation, Status};
use kubeclaw_coordinator::capability::ErrorClass;
use kubeclaw_store::capability_health as store;
use kubeclaw_store::registry::{put_capability, CapabilityManifest};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};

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
