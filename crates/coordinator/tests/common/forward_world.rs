//! Replicas of one coordinator set for the gateway forwarding tests (HA R10): real gateway routers over one database and one keyring,
//! each with its own `LiveTurns` and `Forwarder`, a counting stub LLM upstream, and stub peers a test scripts.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::routing::post;
use axum::Router;
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::forward::{Forwarder, Lookup, OwnerKey, OwnerSource, PgOwners};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::{LiveTurnGuard, LiveTurns};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::coordinator_instance::{register, NewInstance};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore};
use uuid::Uuid;

pub const MODEL: &str = "test-model";

/// An owner source that counts its lookups.
pub struct Counting {
    inner: Arc<dyn OwnerSource>,
    pub lookups: AtomicUsize,
}

impl Counting {
    pub fn new(inner: Arc<dyn OwnerSource>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            lookups: AtomicUsize::new(0),
        })
    }

    pub fn count(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl OwnerSource for Counting {
    async fn lookup(&self, key: &OwnerKey) -> anyhow::Result<Lookup> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        self.inner.lookup(key).await
    }
    async fn is_alive(&self, instance: Uuid) -> anyhow::Result<bool> {
        self.inner.is_alive(instance).await
    }
}

/// The stub LLM upstream: counts `POST /anthropic/v1/messages`; once `hold` is called every call parks until `release`.
pub struct Upstream {
    pub addr: SocketAddr,
    state: Arc<UpState>,
}

struct UpState {
    calls: AtomicUsize,
    held: std::sync::atomic::AtomicBool,
    arrived: Notify,
    release: Semaphore,
}

impl Upstream {
    async fn start() -> Self {
        let state = Arc::new(UpState {
            calls: AtomicUsize::new(0),
            held: std::sync::atomic::AtomicBool::new(false),
            arrived: Notify::new(),
            release: Semaphore::new(0),
        });
        let st = state.clone();
        let app = Router::new().route(
            "/anthropic/v1/messages",
            post(move || {
                let st = st.clone();
                async move {
                    st.calls.fetch_add(1, Ordering::SeqCst);
                    st.arrived.notify_one();
                    if st.held.load(Ordering::SeqCst) {
                        st.release.acquire().await.unwrap().forget();
                    }
                    (
                        [("content-type", "application/json")],
                        r#"{"id":"msg_1","type":"message","usage":{"input_tokens":7,"output_tokens":3}}"#,
                    )
                }
            }),
        );
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        Self { addr, state }
    }

    pub fn calls(&self) -> usize {
        self.state.calls.load(Ordering::SeqCst)
    }

    /// From now on a call parks until [`Upstream::release`].
    pub fn hold(&self) {
        self.state.held.store(true, Ordering::SeqCst);
    }

    pub fn release(&self) {
        self.state.release.add_permits(1);
    }

    /// Completes when a call has arrived (a permit stored, so an earlier arrival counts).
    pub async fn arrived(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.state.arrived.notified())
            .await
            .expect("the upstream was reached");
    }
}

/// One replica: its gateway router on a loopback port, its registry row naming that port.
pub struct Replica {
    pub id: Uuid,
    pub state: Arc<GatewayState>,
    pub live: Arc<LiveTurns>,
    pub addr: SocketAddr,
    pub lookups: Arc<Counting>,
}

pub struct World {
    pub pool: PgPool,
    pub ring: KeyRing,
    pub upstream: Upstream,
    pub user: Uuid,
    /// The live-turn set of every replica built here: a turn token binds to a call opened on whichever one holds its turn.
    lives: std::sync::Mutex<Vec<Arc<LiveTurns>>>,
    _g: kubeclaw_test_support::Guard,
}

pub fn gateway_config() -> GatewayConfig {
    GatewayConfig {
        run_scope: Default::default(),
        max_pre_auth: kubeclaw_coordinator::gateway::permits::DEFAULT_MAX_PRE_AUTH,
        pools: kubeclaw_coordinator::gateway::permits::PoolConfig::default(),
        messages_server_tools: vec![],
        max_service_calls_per_minute: 3000,
        allowed_models: vec![MODEL.into()],
        max_tokens_cap: 100,
        max_nested_calls_per_turn: 32,
        max_nested_calls_per_task: 256,
        max_depth: 3,
        identity_token_max_bytes: 4096,
        embeddings: None,
        chat: None,
    }
}

pub fn messages_body() -> Value {
    json!({"model": MODEL, "max_tokens": 10, "messages": [{"role": "user", "content": "hi"}]})
}

pub fn metric_value(series: &str) -> f64 {
    kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| {
            l.strip_prefix(series)
                .and_then(|r| r.trim().parse::<f64>().ok())
        })
        .unwrap_or(0.0)
}

/// What a test sees of a response.
pub struct Reply {
    pub status: u16,
    pub headers: reqwest::header::HeaderMap,
    pub text: String,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or(Value::Null)
    }

    /// The refusal code: the text before the first colon of the error message (both shapes).
    pub fn code(&self) -> String {
        self.json()["error"]["message"]
            .as_str()
            .and_then(|m| m.split(':').next())
            .unwrap_or("")
            .to_owned()
    }
}

pub async fn send(
    addr: SocketAddr,
    method: reqwest::Method,
    path: &str,
    token: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Reply {
    let mut req = reqwest::Client::new()
        .request(method, format!("http://{addr}{path}"))
        .header("x-api-key", token)
        .header("content-type", "application/json")
        .body(body);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.unwrap();
    let (status, headers) = (resp.status().as_u16(), resp.headers().clone());
    Reply {
        status,
        headers,
        text: resp.text().await.unwrap_or_default(),
    }
}

pub async fn post_json(
    addr: SocketAddr,
    path: &str,
    token: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> Reply {
    send(
        addr,
        reqwest::Method::POST,
        path,
        token,
        headers,
        serde_json::to_vec(body).unwrap(),
    )
    .await
}

impl World {
    pub async fn new() -> Self {
        let (pool, g) = kubeclaw_test_support::fresh_db().await;
        use kubeclaw_test_support::fixtures::{grant_role, insert_channel, insert_user};
        insert_channel(&pool, "chan", "oidc_jwt").await;
        let user = insert_user(&pool, "u", None, "active").await;
        sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('rag', $1, 'http://rag:8080/mcp', '{}', '{}', '{\"llm\": true}'::jsonb)")
            .bind(format!("registry.example/rag@sha256:{}", "0".repeat(64)))
            .execute(&pool)
            .await
            .unwrap();
        grant_role(&pool, "user", &user.to_string(), "llm:messages").await;
        grant_role(&pool, "channel_instance", "chan", "llm:messages").await;
        Self {
            pool,
            ring: KeyRing::generate("k1"),
            upstream: Upstream::start().await,
            user,
            lives: Default::default(),
            _g: g,
        }
    }

    /// A replica with a forwarder over the store's owner lookup.
    pub async fn replica(&self) -> Replica {
        self.replica_with(None, None, true).await
    }

    /// `source` replaces the store lookup, `pool_cap` sets every permit pool and the pre-auth pool, `forward` false builds none.
    pub async fn replica_with(
        &self,
        source: Option<Arc<dyn OwnerSource>>,
        pool_cap: Option<usize>,
        forward: bool,
    ) -> Replica {
        let id = Uuid::new_v4();
        self.replica_as(
            id,
            Arc::new(LiveTurns::default()),
            source,
            pool_cap,
            forward,
        )
        .await
    }

    pub async fn replica_as(
        &self,
        id: Uuid,
        live: Arc<LiveTurns>,
        source: Option<Arc<dyn OwnerSource>>,
        pool_cap: Option<usize>,
        forward: bool,
    ) -> Replica {
        self.replica_tuned(id, live, source, pool_cap, forward, |s| s)
            .await
    }

    /// [`Self::replica_as`] whose gateway state `tune` adjusts before it is shared (capabilities, cancel broadcast, output rules).
    pub async fn replica_tuned(
        &self,
        id: Uuid,
        live: Arc<LiveTurns>,
        source: Option<Arc<dyn OwnerSource>>,
        pool_cap: Option<usize>,
        forward: bool,
        tune: impl FnOnce(GatewayState) -> GatewayState,
    ) -> Replica {
        let mut state = GatewayState::try_new(
            self.pool.clone(),
            Arc::new(SqlPolicyEngine::new(self.pool.clone())),
            Some(self.ring.clone()),
            live.clone(),
            gateway_config(),
            &format!("http://{}", self.upstream.addr),
        )
        .expect("gateway state");
        if let Some(n) = pool_cap {
            state = state.with_max_pre_auth(n).with_pools(
                kubeclaw_coordinator::gateway::permits::PoolConfig::uniform(n),
            );
        }
        let state = tune(state);
        self.lives.lock().unwrap().push(live.clone());
        let source = source.unwrap_or_else(|| Arc::new(PgOwners(self.pool.clone())));
        let lookups = Counting::new(source);
        let state = Arc::new(state);
        if forward {
            state.set_forwarder(Forwarder::new(lookups.clone(), id, Duration::from_secs(2)));
        }
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        self.register_instance(id, addr.port()).await;
        let app = router(state.clone());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        Replica {
            id,
            state,
            live,
            addr,
            lookups,
        }
    }

    pub async fn register_instance(&self, id: Uuid, port: u16) {
        register(
            &self.pool,
            &NewInstance {
                id,
                pod_name: format!("pod-{id}"),
                pod_ip: "127.0.0.1".into(),
                gateway_port: i32::from(port),
                admin_port: i32::from(port),
                grpc_port: 9004,
                tls: false,
                binary_version: "0.1.0".into(),
                schema_version: 118,
                mode: "active".into(),
            },
        )
        .await
        .unwrap();
    }

    /// A replica row serving `app` on a loopback port: a scripted peer.
    pub async fn stub_peer(&self, app: Router) -> Uuid {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let id = Uuid::new_v4();
        self.register_instance(id, port).await;
        id
    }

    /// An alive replica row whose port refuses connections.
    pub async fn dead_port_peer(&self) -> Uuid {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let id = Uuid::new_v4();
        self.register_instance(id, port).await;
        id
    }

    /// An alive replica row that accepts connections and counts them (and never answers).
    pub async fn counting_peer(&self) -> (Uuid, Arc<AtomicUsize>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let n = accepted.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = l.accept().await {
                n.fetch_add(1, Ordering::SeqCst);
                held.push(s);
            }
        });
        let id = Uuid::new_v4();
        self.register_instance(id, port).await;
        (id, accepted)
    }

    /// The `turn` row of `turn_id`, owned by `owner` (an alive replica row).
    pub async fn turn_row(&self, owner: Uuid, turn_id: &str) {
        sqlx::query(
            "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until) \
             VALUES ($1::uuid, 'inbound', 'chan', $4, $2, 'running', $3, now() + interval '1 minute')",
        )
        .bind(turn_id)
        .bind(self.user)
        .bind(owner)
        .bind(format!("room-{turn_id}"))
        .execute(&self.pool)
        .await
        .unwrap();
    }

    pub async fn move_turn(&self, turn_id: &str, owner: Uuid) {
        sqlx::query("UPDATE turn SET owner_instance = $2 WHERE id = $1::uuid")
            .bind(turn_id)
            .bind(owner)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// `replica` owns `turn_id`: its row and its live registration (the guard keeps it registered).
    pub async fn own_turn(&self, replica: &Replica, turn_id: &str) -> LiveTurnGuard {
        self.turn_row(replica.id, turn_id).await;
        self.register_live(replica, turn_id)
    }

    pub fn register_live(&self, replica: &Replica, turn_id: &str) -> LiveTurnGuard {
        replica
            .live
            .register(turn_id, PrincipalId(self.user), 0, 4)
            .unwrap()
    }

    /// The call id of a call opened now on the replica that holds `turn_id` live (held for the rest of the test, as a call that never
    /// returns); a stand-in id when no replica holds the turn.
    pub fn open_call_on_owner(&self, turn_id: &str) -> String {
        let live = self
            .lives
            .lock()
            .unwrap()
            .iter()
            .find(|l| l.is_live(turn_id))
            .cloned();
        match live.and_then(|l| l.open_call(turn_id)) {
            Some(call) => {
                let cid = call.cid().to_string();
                std::mem::forget(call);
                cid
            }
            None => DelegationClaims::test_turn_cid(),
        }
    }

    pub fn mint_turn_token(&self, turn_id: &str, agent_run: Option<Uuid>) -> String {
        let cid = self.open_call_on_owner(turn_id);
        self.mint_turn_token_for_call(turn_id, agent_run, &cid)
    }

    /// A turn token bound to the call `cid`, which the caller opened (and holds) on the replica that owns the turn.
    pub fn mint_turn_token_for_call(
        &self,
        turn_id: &str,
        agent_run: Option<Uuid>,
        cid: &str,
    ) -> String {
        self.mint(&DelegationClaims {
            tree: None,
            cid: Some(cid.to_string()),
            agent_run: agent_run.map(|r| r.to_string()),
            guard_hops: None,
            sub: self.user.to_string(),
            via: "capability:rag".into(),
            mode: DelegationMode::Turn,
            turn_id: Some(turn_id.into()),
            channel_instance: Some("chan".into()),
            conversation_ref: Some("conv".into()),
            depth: 1,
            epoch: None,
            task_id: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        })
    }

    pub fn mint(&self, claims: &DelegationClaims) -> String {
        self.ring
            .mint_delegation(claims, Duration::from_secs(120))
            .unwrap()
    }

    pub async fn audit_rows(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1")
            .bind(self.user)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    pub async fn usage_rows(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM llm_usage")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

pub fn new_turn_id() -> String {
    Uuid::new_v4().to_string()
}
