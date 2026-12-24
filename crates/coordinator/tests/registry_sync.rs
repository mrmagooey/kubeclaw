//! `RegistrySync` across two replicas on one database (HA R5, Task 6): a registry write on A reaches B's caches within the poll.
//! Two `RegistrySync` targets on one database are fine for row logic; each side has its own health handle, listing cache and registry.

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_coordinator::capability::health::{CapabilityHealth, Observation, Status};
use kubeclaw_coordinator::capability::ErrorClass;
use kubeclaw_coordinator::gateway::listing::ListingCache;
use kubeclaw_coordinator::leader::LeaderGate;
use kubeclaw_coordinator::registry_sync::{RegistrySync, SyncTargets};
use kubeclaw_coordinator::ConnectionRegistry;
use kubeclaw_store::capability_health as store;
use kubeclaw_store::registry::{self, CapabilityManifest};
use kubeclaw_store::registry_generation;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::{Duration, Instant};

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

async fn put(pool: &PgPool, name: &str, host: &str) {
    registry::put_capability(
        pool,
        &manifest(
            name,
            &format!("http://{host}.acme.svc.cluster.local:8080/mcp"),
        ),
    )
    .await
    .unwrap();
}

/// One replica's caches and poller.
struct Replica {
    targets: SyncTargets,
    sync: Arc<RegistrySync>,
}

fn replica(pool: &PgPool, health: CapabilityHealth, gate: LeaderGate, pace: Duration) -> Replica {
    let targets = SyncTargets {
        health: Arc::new(health),
        listings: Arc::new(ListingCache::default()),
        channels: Arc::new(ConnectionRegistry::new()),
    };
    let sync = RegistrySync::new(pool.clone(), targets.clone(), gate).with_period(pace);
    Replica { targets, sync }
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

const FAST: Duration = Duration::from_millis(100);

#[tokio::test]
async fn a_capability_put_on_a_is_seen_by_b_within_the_poll() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put(&pool, "docs", "docs").await;
    let a_health = CapabilityHealth::load(pool.clone()).await.unwrap();
    let b_health = CapabilityHealth::load(pool.clone()).await.unwrap();
    let b = replica(&pool, b_health.clone(), LeaderGate::follower(), FAST);
    // B has probed the capability (health row, entry not unknown) and cached a listing.
    let epoch = b_health.epoch("docs");
    b_health.record(
        "docs",
        epoch,
        Observation::Failure(ErrorClass::ConnectRefused, None),
    );
    b_health.wait_for_writes().await;
    b.targets.listings.seed("docs", epoch).await;
    b.sync.prime().await.unwrap();
    let before = b_health.epoch("docs");
    let (_trigger, shutdown) = Shutdown::channel();
    b.sync.spawn(shutdown);
    // A changes the manifest (a new endpoint), which deletes the health row in its transaction.
    put(&pool, "docs", "docs-v2").await;
    let _ = a_health;
    until("B resets the entry", || {
        b_health
            .snapshot("docs")
            .is_some_and(|s| s.status == Status::Unknown)
            && b_health.epoch("docs") > before
    })
    .await;
    until("B drops its listing", || b.targets.listings.held() == 0).await;
}

#[tokio::test]
async fn a_capability_delete_on_a_resets_b() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put(&pool, "docs", "docs").await;
    let b_health = CapabilityHealth::load(pool.clone()).await.unwrap();
    let b = replica(&pool, b_health.clone(), LeaderGate::follower(), FAST);
    let epoch = b_health.epoch("docs");
    b_health.record(
        "docs",
        epoch,
        Observation::Failure(ErrorClass::ConnectRefused, None),
    );
    b_health.wait_for_writes().await;
    b.targets.listings.seed("docs", epoch).await;
    b.sync.prime().await.unwrap();
    let before = b_health.epoch("docs");
    let (_trigger, shutdown) = Shutdown::channel();
    b.sync.spawn(shutdown);
    assert!(registry::delete_capability(&pool, "docs").await.unwrap());
    until("B resets the entry", || {
        b_health.epoch("docs") > before && !b_health.is_unreachable("docs")
    })
    .await;
    until("B drops its listing", || b.targets.listings.held() == 0).await;
}

#[tokio::test]
async fn an_acks_flip_on_a_is_seen_by_b() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    registry::put_channel(
        &pool,
        &kubeclaw_store::registry::ChannelManifest {
            type_: "slack".into(),
            image: Some(format!("ghcr.io/kubeclaw/slack@sha256:{}", "a".repeat(64))),
            credential_mode: "brokered".into(),
            verification: "signed_webhook".into(),
            features: Some(serde_json::json!({})),
            allowed_entries: vec![],
            verification_config: Some(serde_json::json!({})),
        },
    )
    .await
    .unwrap();
    registry::put_channel_instance(
        &pool,
        "slack-1",
        "slack",
        &serde_json::json!({}),
        None,
        Some("slack-signing"),
        Some("T1"),
        None,
        None,
        kubeclaw_store::GroupPolicy::DmOnly,
        &Default::default(),
        None,
    )
    .await
    .unwrap();
    let b = replica(
        &pool,
        CapabilityHealth::new(pool.clone()),
        LeaderGate::follower(),
        FAST,
    );
    b.sync.prime().await.unwrap();
    b.targets
        .channels
        .load_acks_flags(registry::load_acks_flags(&pool).await.unwrap());
    assert!(!b.targets.channels.instance_acks("slack-1"));
    let (_trigger, shutdown) = Shutdown::channel();
    b.sync.spawn(shutdown);
    assert!(registry::set_acks(&pool, "slack-1", true).await.unwrap());
    until("B sees the flip", || {
        b.targets.channels.instance_acks("slack-1")
    })
    .await;
}

#[tokio::test]
async fn a_probe_failure_written_by_the_leader_reaches_a_follower_without_a_manifest_change() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put(&pool, "docs", "docs").await;
    let a_health = CapabilityHealth::load(pool.clone()).await.unwrap();
    let b_health = CapabilityHealth::load(pool.clone()).await.unwrap();
    let b = replica(&pool, b_health.clone(), LeaderGate::follower(), FAST);
    b.sync.prime().await.unwrap();
    let generation = registry_generation::current(&pool).await.unwrap();
    let (_trigger, shutdown) = Shutdown::channel();
    b.sync.spawn(shutdown);
    // A is the leader: it records three failures (unknown -> unreachable on the third) and the throttled writer persists them.
    for _ in 0..3 {
        let e = a_health.epoch("docs");
        a_health.record(
            "docs",
            e,
            Observation::Failure(ErrorClass::ConnectRefused, None),
        );
    }
    a_health.wait_for_writes().await;
    assert_eq!(
        store::get(&pool, "docs").await.unwrap().unwrap().status,
        "unreachable"
    );
    until("B hears the leader's probe", || {
        b_health.is_unreachable("docs")
    })
    .await;
    assert_eq!(
        registry_generation::current(&pool).await.unwrap(),
        generation,
        "a probe write does not bump the generation"
    );
}

#[tokio::test]
async fn a_demoted_leader_reloads_health_written_behind_its_back() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put(&pool, "docs", "docs").await;
    let other = CapabilityHealth::load(pool.clone()).await.unwrap();
    let health = CapabilityHealth::load(pool.clone()).await.unwrap();
    // A gate that is the leader now and loses it on its next verification (it has no lock session to confirm).
    let gate = LeaderGate::follower();
    gate.promote();
    let r = replica(&pool, health.clone(), gate.clone(), FAST);
    r.sync.tick().await.unwrap();
    // Another process (the real leader) persists three failures for `docs`.
    for _ in 0..3 {
        let e = other.epoch("docs");
        other.record(
            "docs",
            e,
            Observation::Failure(ErrorClass::ConnectRefused, None),
        );
    }
    other.wait_for_writes().await;
    assert_eq!(
        store::get(&pool, "docs").await.unwrap().unwrap().status,
        "unreachable"
    );
    r.sync.tick().await.unwrap();
    assert!(
        !health.is_unreachable("docs"),
        "a leader's tick keeps its own in-memory counters"
    );
    assert!(!gate.verify().await, "the gate demotes");
    assert!(!gate.is_leader());
    r.sync.tick().await.unwrap();
    assert!(
        health.is_unreachable("docs"),
        "the first tick after the demotion reloads the row"
    );
}

#[tokio::test]
async fn a_database_outage_leaves_the_last_values_and_recovers() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put(&pool, "docs", "docs").await;
    // B polls through a pool whose statements time out, so a held table lock is an outage that ends when the lock does.
    let impatient = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .after_connect(|c, _| {
            Box::pin(async move {
                sqlx::query("SET statement_timeout = 300")
                    .execute(c)
                    .await
                    .map(|_| ())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let b_health = CapabilityHealth::load(pool.clone()).await.unwrap();
    let b = replica(&impatient, b_health.clone(), LeaderGate::follower(), FAST);
    b.targets.listings.seed("docs", 1).await;
    b.sync.prime().await.unwrap();
    let primed = b.sync.seen().unwrap();
    let mut outage = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE registry_generation IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *outage)
        .await
        .unwrap();
    assert!(
        b.sync.tick().await.is_err(),
        "the pass fails while the database does not answer"
    );
    assert_eq!(
        b.targets.listings.held(),
        1,
        "B keeps serving its last values"
    );
    assert_eq!(b.sync.seen(), Some(primed));
    outage.rollback().await.unwrap();
    put(&pool, "docs", "docs-v2").await;
    let (_trigger, shutdown) = Shutdown::channel();
    b.sync.spawn(shutdown);
    until("B catches up", || {
        b.sync.seen().is_some_and(|g| g > primed) && b.targets.listings.held() == 0
    })
    .await;
}
