//! The signal bus's first consumers (HA R6, Task 3): a registry write on replica A reaches B's caches by a notify, and an `/mcp`
//! `notifications/cancelled` that finds no local call on A cancels the call on B. Two gateways and two buses on one database are fine
//! for row and routing logic; process-global state (loop names, metrics) is serialised by `SERIAL`.
mod common;

use kubeclaw_broker::shutdown::{Shutdown, Trigger};
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::capability::health::CapabilityHealth;
use kubeclaw_coordinator::capability::{CallResult, CapabilityClient, McpTool};
use kubeclaw_coordinator::gateway::listing::ListingCache;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::leader::LeaderGate;
use kubeclaw_coordinator::registry_sync::{RegistrySync, SyncTargets};
use kubeclaw_coordinator::signal_bus::SignalBus;
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::ConnectionRegistry;
use kubeclaw_policy::SqlPolicyEngine;
use serde_json::{json, Value};
use sqlx::postgres::{PgListener, PgPoolOptions};
use sqlx::PgPool;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const CANCELLED: &str = "the caller cancelled the call";

async fn until<F: FnMut() -> bool>(what: &str, mut f: F) {
    let end = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A callee whose `tools/call` never answers; `dropped` flips when the call's future is dropped (it was cancelled).
#[derive(Default)]
struct Blocker {
    dialled: AtomicUsize,
    dropped: Arc<AtomicBool>,
    /// Callee call futures dropped so far (each cancelled or ended call counts one).
    drops: Arc<AtomicUsize>,
}
struct DropFlag(Arc<AtomicBool>, Arc<AtomicUsize>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        self.1.fetch_add(1, Ordering::SeqCst);
    }
}
#[async_trait::async_trait]
impl CapabilityClient for Blocker {
    async fn list_tools(&self, _endpoint: &str, _token: &str) -> anyhow::Result<Vec<McpTool>> {
        Ok(vec![McpTool {
            name: "lookup".into(),
            description: "lookup tool".into(),
            input_schema: json!({"type": "object"}),
            title: None,
            output_schema: None,
            annotations: None,
        }])
    }
    async fn call_tool(
        &self,
        _endpoint: &str,
        _token: &str,
        _tool: &str,
        _args: Value,
        _delegation: Option<&str>,
        _call: &kubeclaw_coordinator::CallContext,
    ) -> anyhow::Result<CallResult> {
        self.dialled.fetch_add(1, Ordering::SeqCst);
        let _flag = DropFlag(self.dropped.clone(), self.drops.clone());
        std::future::pending::<()>().await;
        unreachable!()
    }
}

fn config() -> GatewayConfig {
    GatewayConfig {
        run_scope: Default::default(),
        max_pre_auth: kubeclaw_coordinator::gateway::permits::DEFAULT_MAX_PRE_AUTH,
        pools: kubeclaw_coordinator::gateway::permits::PoolConfig::default(),
        messages_server_tools: vec![],
        max_service_calls_per_minute: 3000,
        allowed_models: vec!["m".into()],
        max_tokens_cap: 100,
        max_nested_calls_per_turn: 32,
        max_nested_calls_per_task: 256,
        max_depth: 3,
        identity_token_max_bytes: 4096,
        embeddings: None,
        chat: None,
    }
}

/// One replica: a gateway, its blocking callee, its bus (connected) and the task applying peers' cancels.
struct Replica {
    addr: std::net::SocketAddr,
    live: Arc<LiveTurns>,
    callee: Arc<Blocker>,
    bus: Arc<SignalBus>,
    _agents: Arc<kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher>,
}

async fn replica(pool: &PgPool, url: &str, ring: &KeyRing, shutdown: &Shutdown) -> Replica {
    replica_with(pool, url, ring, shutdown, true).await
}

/// `broadcast` is the active-mode setting: a single coordinator does not send `kc_mcp_cancel`.
async fn replica_with(
    pool: &PgPool,
    url: &str,
    ring: &KeyRing,
    shutdown: &Shutdown,
    broadcast: bool,
) -> Replica {
    let callee = Arc::new(Blocker::default());
    let live = Arc::new(LiveTurns::default());
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        live.clone(),
        config(),
        "http://127.0.0.1:1",
    )
    .unwrap()
    .with_capabilities(callee.clone())
    .with_mcp_deadline(Duration::from_secs(20))
    .with_cancel_broadcast(broadcast);
    let agents = common::wire_launcher(
        &state,
        kubeclaw_coordinator::turn::TurnDeps {
            live_turns: live.clone(),
            ..common::test_deps(pool.clone())
        },
    );
    state.set_output_rules(kubeclaw_coordinator::output_rules::OutputRules::empty());
    let bus = SignalBus::new();
    state.spawn_mcp_cancel_listener(&bus, shutdown.clone());
    bus.spawn(url.to_string(), shutdown.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = router(Arc::new(state));
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    until("the bus connects", || bus.connected()).await;
    Replica {
        addr,
        live,
        callee,
        bus,
        _agents: agents,
    }
}

struct World {
    pool: PgPool,
    url: String,
    ring: KeyRing,
    trigger: Trigger,
    shutdown: Shutdown,
    _guard: kubeclaw_test_support::Guard,
}

async fn world() -> World {
    let (url, guard) = kubeclaw_test_support::fresh_db_url().await;
    let pool = guard.connect(PgPoolOptions::new()).await;
    let (trigger, shutdown) = Shutdown::channel();
    World {
        pool,
        url,
        ring: KeyRing::generate("k1"),
        trigger,
        shutdown,
        _guard: guard,
    }
}

async fn insert_user(pool: &PgPool, name: &str, kind: &str) -> Uuid {
    sqlx::query_scalar(r#"INSERT INTO "user" (username, kind) VALUES ($1, $2) RETURNING id"#)
        .bind(name)
        .bind(kind)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn grant(pool: &PgPool, subject_kind: &str, subject_id: &str, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("r-{role_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)")
        .bind(role_id)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(subject_kind)
        .bind(subject_id)
        .execute(pool)
        .await
        .unwrap();
}

async fn insert_capability(pool: &PgPool, name: &str, uses: Value) {
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ($1, $2, $3, '{}', '{}', $4)")
        .bind(name)
        .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
        .bind(format!("http://{name}:8080/mcp"))
        .bind(&uses)
        .execute(pool)
        .await
        .unwrap();
}

async fn insert_channel(pool: &PgPool) {
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ('chan-type', $1, 'brokered', 'oidc_jwt', '{}'::jsonb)")
        .bind(format!("registry.example/c@sha256:{}", "0".repeat(64)))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ('chan', 'chan-type', '{}'::jsonb, NULL)").execute(pool).await.unwrap();
}

/// Capabilities `summarise` (the caller, declaring `rag`) and `rag`, and the channel; returns the registry rows' common setup.
async fn seed_capabilities(pool: &PgPool) {
    insert_capability(pool, "summarise", json!({"capabilities": ["rag"]})).await;
    insert_capability(pool, "rag", json!({})).await;
    insert_channel(pool).await;
}

/// A human who may call `rag`, and a token for turn `t1` as that human via `summarise`.
async fn turn_user(w: &World, name: &str) -> (Uuid, String) {
    let user = insert_user(&w.pool, name, "human").await;
    grant(&w.pool, "user", &user.to_string(), "capability:rag").await;
    grant(&w.pool, "channel_instance", "chan", "capability:rag").await;
    (user, mint(&w.ring, &claims(user, DelegationMode::Turn)))
}

/// A service principal that may call `rag`, and a service-scope token as it (the scope that still broadcasts its cancel, HA R10).
async fn service_caller(w: &World, name: &str) -> (Uuid, String) {
    let svc = insert_user(&w.pool, &format!("svc:{name}"), "service").await;
    grant(&w.pool, "user", &svc.to_string(), "capability:rag").await;
    (svc, mint(&w.ring, &claims(svc, DelegationMode::Service)))
}

fn claims(sub: Uuid, mode: DelegationMode) -> DelegationClaims {
    let turn = matches!(mode, DelegationMode::Turn);
    DelegationClaims {
        tree: None,
        cid: turn.then(DelegationClaims::test_turn_cid),
        agent_run: None,
        guard_hops: None,
        sub: sub.to_string(),
        via: "capability:summarise".into(),
        mode,
        turn_id: turn.then(|| "t1".to_string()),
        channel_instance: turn.then(|| "chan".to_string()),
        conversation_ref: turn.then(|| "conv".to_string()),
        depth: 1,
        epoch: (!turn).then_some(0),
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    }
}

fn mint(ring: &KeyRing, c: &DelegationClaims) -> String {
    ring.mint_delegation(c, Duration::from_secs(120)).unwrap()
}

async fn call_with_id(addr: std::net::SocketAddr, token: &str, id: i64) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "rag__lookup", "arguments": {"q": 1}}}))
        .send()
        .await
        .unwrap();
    let s = resp.status().as_u16();
    (s, resp.json::<Value>().await.unwrap_or(Value::Null))
}

async fn cancel(addr: std::net::SocketAddr, token: &str, id: i64) -> u16 {
    reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}}))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

fn text(v: &Value) -> Value {
    v["result"]["content"][0]["text"].clone()
}

fn manifest(name: &str) -> kubeclaw_store::registry::CapabilityManifest {
    kubeclaw_store::registry::CapabilityManifest {
        upstream: None,
        tools: None,
        approval_tools: Vec::new(),
        parallel_tools: Vec::new(),
        name: name.to_string(),
        image: format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
        endpoint: format!("http://{name}.acme.svc.cluster.local:8080/mcp"),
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

#[tokio::test]
async fn a_registry_write_on_a_applies_on_b_within_a_notify_not_a_poll() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let bus_b = SignalBus::new();
    let targets = SyncTargets {
        health: Arc::new(CapabilityHealth::new(w.pool.clone())),
        listings: Arc::new(ListingCache::default()),
        channels: Arc::new(ConnectionRegistry::new()),
    };
    // B's period is an hour: only a signal (or the bus's connect resync) can run a pass in time.
    let sync = RegistrySync::new(w.pool.clone(), targets.clone(), LeaderGate::follower())
        .with_period(Duration::from_secs(3600))
        .with_bus(&bus_b);
    sync.spawn(w.shutdown.clone());
    bus_b.spawn(w.url.clone(), w.shutdown.clone());
    until("B's bus connects", || bus_b.connected()).await;
    until("B's first pass", || sync.seen().is_some()).await;
    // A first write settles the connect resync, so the next one can only be a notify.
    kubeclaw_store::registry::put_capability(&w.pool, &manifest("one"))
        .await
        .unwrap();
    let after_one = kubeclaw_store::registry_generation::current(&w.pool)
        .await
        .unwrap();
    until("the first write is applied", || {
        sync.seen() == Some(after_one)
    })
    .await;
    targets.listings.seed("one", 1).await;
    assert_eq!(targets.listings.held(), 1);
    kubeclaw_store::registry::put_capability(&w.pool, &manifest("two"))
        .await
        .unwrap();
    let after_two = kubeclaw_store::registry_generation::current(&w.pool)
        .await
        .unwrap();
    until("the notify runs a pass", || sync.seen() == Some(after_two)).await;
    assert_eq!(
        targets.listings.held(),
        0,
        "the listing cache was cleared by the signalled pass"
    );
    w.trigger.fire();
}

/// A turn-scope call registered on B, cancelled through A: the cancel is not broadcast (HA R10: it travels with the forward step to the
/// turn's owner instead), so A finds nothing and B's call keeps running until its own caller cancels it.
#[tokio::test]
async fn a_turn_scope_mcp_cancel_through_a_is_not_broadcast_to_b() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    seed_capabilities(&w.pool).await;
    let (user, _) = turn_user(&w, "ursula").await;
    let a = replica(&w.pool, &w.url, &w.ring, &w.shutdown).await;
    let b = replica(&w.pool, &w.url, &w.ring, &w.shutdown).await;
    let _live_a = a
        .live
        .register("t1", kubeclaw_store::PrincipalId(Uuid::nil()), 0, 4)
        .unwrap();
    let _live_b = b
        .live
        .register("t1", kubeclaw_store::PrincipalId(Uuid::nil()), 0, 4)
        .unwrap();
    // The call runs on B: its delegation is bound to a call opened on B's live turn.
    let mut c = claims(user, DelegationMode::Turn);
    common::bind_call(&b.live, &mut c);
    let token = mint(&w.ring, &c);
    // The cancel arrives through A: its own delegation of a call in A's set (the cancel key does not include the call id).
    let mut c = claims(user, DelegationMode::Turn);
    common::bind_call(&a.live, &mut c);
    let token_a = mint(&w.ring, &c);
    let mut plain = PgListener::connect(&w.url).await.unwrap();
    plain.listen("kc_mcp_cancel").await.unwrap();
    let driver = async {
        until("B dials the callee", || {
            b.callee.dialled.load(Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(cancel(a.addr, &token_a, 41).await, 202);
        // A positive control behind it on the channel: had the cancel notified, its payload would arrive first.
        kubeclaw_store::signal::notify_pool(
            &w.pool,
            kubeclaw_store::signal::Channel::McpCancel,
            "control",
        )
        .await;
        let n = tokio::time::timeout(Duration::from_secs(10), plain.recv())
            .await
            .expect("the control notify arrives")
            .unwrap();
        assert_eq!(n.payload(), "control", "no notify was sent by the cancel");
        assert!(
            !b.callee.dropped.load(Ordering::SeqCst),
            "B's call is still running"
        );
        assert_eq!(cancel(b.addr, &token, 41).await, 202);
    };
    let (_, (s, v)) = tokio::join!(driver, call_with_id(b.addr, &token, 41));
    assert_eq!(s, 200, "{v}");
    assert_eq!(text(&v), json!(CANCELLED), "{v}");
    assert!(b.callee.dropped.load(Ordering::SeqCst));
    assert_eq!(a.callee.dialled.load(Ordering::SeqCst), 0);
    w.trigger.fire();
}

#[tokio::test]
async fn a_service_scope_call_is_cancelled_the_same_way() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    seed_capabilities(&w.pool).await;
    let svc = insert_user(&w.pool, "svc:summarise", "service").await;
    grant(&w.pool, "user", &svc.to_string(), "capability:rag").await;
    let token = mint(&w.ring, &claims(svc, DelegationMode::Service));
    let a = replica(&w.pool, &w.url, &w.ring, &w.shutdown).await;
    let b = replica(&w.pool, &w.url, &w.ring, &w.shutdown).await;
    let driver = async {
        until("B dials the callee", || {
            b.callee.dialled.load(Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(cancel(a.addr, &token, 5).await, 202);
    };
    let (_, (s, v)) = tokio::join!(driver, call_with_id(b.addr, &token, 5));
    assert_eq!(s, 200, "{v}");
    assert_eq!(text(&v), json!(CANCELLED), "{v}");
    assert!(b.callee.dropped.load(Ordering::SeqCst));
    w.trigger.fire();
}

#[tokio::test]
async fn a_mcp_cancel_from_another_caller_cancels_nothing() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    seed_capabilities(&w.pool).await;
    let (_, token) = service_caller(&w, "ursula").await;
    let (_, mallory) = service_caller(&w, "mallory").await;
    let a = replica(&w.pool, &w.url, &w.ring, &w.shutdown).await;
    let b = replica(&w.pool, &w.url, &w.ring, &w.shutdown).await;
    // The owner's call (id 41) and a sentinel under Mallory's own key (id 99), both live on B.
    let driver = async {
        until("B dials both calls", || {
            b.callee.dialled.load(Ordering::SeqCst) == 2
        })
        .await;
        // Mallory's cancel of id 41 (the owner's id, another sub) is broadcast first and must find nothing on B.
        assert_eq!(cancel(a.addr, &mallory, 41).await, 202);
        // Ordering barrier: cancelling the sentinel is a later notify on the same channel, so once the sentinel's call future is
        // dropped, B has already handled Mallory's first notify.
        assert_eq!(cancel(a.addr, &mallory, 99).await, 202);
        until("the sentinel is cancelled", || {
            b.callee.drops.load(Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(
            b.callee.drops.load(Ordering::SeqCst),
            1,
            "only the sentinel ended; the owner's call is still running"
        );
        assert_eq!(cancel(a.addr, &token, 41).await, 202);
    };
    let (_, (s, v), (s2, v2)) = tokio::join!(
        driver,
        call_with_id(b.addr, &token, 41),
        call_with_id(b.addr, &mallory, 99)
    );
    assert_eq!((s, s2), (200, 200), "{v} {v2}");
    assert_eq!(
        text(&v2),
        json!(CANCELLED),
        "the sentinel was cancelled by its own caller: {v2}"
    );
    assert_eq!(
        text(&v),
        json!(CANCELLED),
        "the owner's own cancel ended it: {v}"
    );
    assert_eq!(b.callee.drops.load(Ordering::SeqCst), 2);
    w.trigger.fire();
}

#[tokio::test]
async fn a_cancel_that_finds_no_local_call_notifies_and_changes_nothing() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    seed_capabilities(&w.pool).await;
    let (_, token) = service_caller(&w, "ursula").await;
    let a = replica(&w.pool, &w.url, &w.ring, &w.shutdown).await;
    let mut plain = PgListener::connect(&w.url).await.unwrap();
    plain.listen("kc_mcp_cancel").await.unwrap();
    assert_eq!(cancel(a.addr, &token, 9).await, 202);
    let n = tokio::time::timeout(Duration::from_secs(10), plain.recv())
        .await
        .expect("a notify arrives")
        .unwrap();
    assert_eq!(n.channel(), "kc_mcp_cancel");
    assert_eq!(n.payload().len(), 64);
    assert!(
        n.payload()
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "a lowercase hex hash, no identifiers"
    );
    assert!(!n.payload().contains("ursula") && !n.payload().contains("t1"));
    assert_eq!(a.callee.dialled.load(Ordering::SeqCst), 0);
    assert!(!a.callee.dropped.load(Ordering::SeqCst));
    w.trigger.fire();
}

#[tokio::test]
async fn a_cancel_that_finds_no_local_call_sends_no_notify_in_single_mode() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    seed_capabilities(&w.pool).await;
    let (_, token) = service_caller(&w, "ursula").await;
    let a = replica_with(&w.pool, &w.url, &w.ring, &w.shutdown, false).await;
    let mut plain = PgListener::connect(&w.url).await.unwrap();
    plain.listen("kc_mcp_cancel").await.unwrap();
    assert_eq!(cancel(a.addr, &token, 9).await, 202);
    // A positive control follows on the same channel: had the cancel notified, it would arrive first.
    kubeclaw_store::signal::notify_pool(
        &w.pool,
        kubeclaw_store::signal::Channel::McpCancel,
        "control",
    )
    .await;
    let n = tokio::time::timeout(Duration::from_secs(10), plain.recv())
        .await
        .expect("the control notify arrives")
        .unwrap();
    assert_eq!(n.payload(), "control", "no notify was sent by the cancel");
    w.trigger.fire();
}

#[tokio::test]
async fn an_mcp_cancel_with_the_notify_dropped_is_not_retried() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    seed_capabilities(&w.pool).await;
    let (_, token) = service_caller(&w, "ursula").await;
    let a = replica(&w.pool, &w.url, &w.ring, &w.shutdown).await;
    let b = replica(&w.pool, &w.url, &w.ring, &w.shutdown).await;
    b.bus.drop_notifications(true);
    let mut plain = PgListener::connect(&w.url).await.unwrap();
    plain.listen("kc_mcp_cancel").await.unwrap();
    let driver = async {
        until("B dials the callee", || {
            b.callee.dialled.load(Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(cancel(a.addr, &token, 41).await, 202);
        tokio::time::timeout(Duration::from_secs(10), plain.recv())
            .await
            .expect("the notify was sent")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await; // negative check: nothing happens, so there is nothing to wait for
        assert!(
            !b.callee.dropped.load(Ordering::SeqCst),
            "a dropped notify cancels nothing"
        );
        b.bus.drop_notifications(false);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !b.callee.dropped.load(Ordering::SeqCst),
            "and it is not retried"
        );
        // Notifications back on: a second cancel is heard and ends the call.
        assert_eq!(cancel(a.addr, &token, 41).await, 202);
    };
    let (_, (s, v)) = tokio::join!(driver, call_with_id(b.addr, &token, 41));
    assert_eq!(s, 200, "{v}");
    assert_eq!(text(&v), json!(CANCELLED), "{v}");
    w.trigger.fire();
}
