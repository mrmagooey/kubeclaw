//! Fixtures of the active/active outbound tests (HA R9): one database, a few coordinator "replicas" on it, each with its own registry,
//! session presence, signal bus (listening on the real database) and session watch. Included with `#[path]`, so it is not a test target.
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::shutdown::{Shutdown, Trigger};
use kubeclaw_coordinator::channel::outbound_route::ActiveOutbound;
use kubeclaw_coordinator::channel::presence::{attach_registered, SessionPresence};
use kubeclaw_coordinator::channel::registry::SessionId;
use kubeclaw_coordinator::channel::session_watch::SessionWatch;
use kubeclaw_coordinator::channel::sink::RegistryOutboundSink;
use kubeclaw_coordinator::signal_bus::SignalBus;
use kubeclaw_coordinator::ConnectionRegistry;
use kubeclaw_proto::channel::coordinator_msg::Payload;
use kubeclaw_proto::channel::{CoordinatorMsg, Features};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::coordinator_instance::{register as register_replica, NewInstance};
use kubeclaw_test_support::fixtures::insert_channel;
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tonic::Status;
use uuid::Uuid;

pub const WITHIN: Duration = Duration::from_secs(20);

/// The credential hash every fixture session proves and every fixture instance stores, so the revoke re-check leaves them alone.
pub const HASH: &str = "abababababababababababababababababababababababababababababababab";

/// The conversation every fixture instance has.
pub const REF: &str = "room-1";

pub struct Replica {
    pub id: Uuid,
    pub registry: Arc<ConnectionRegistry>,
    pub presence: Arc<SessionPresence>,
    pub watch: Arc<SessionWatch>,
    pub bus: Arc<SignalBus>,
    /// The outbox delivery path of this replica (its drain is called by the test, or started with `spawn_drain`).
    pub active: Arc<ActiveOutbound>,
    /// The owner sink of this replica's turns, in active mode.
    pub sink: Arc<RegistryOutboundSink>,
}

pub struct World {
    pub pool: PgPool,
    pub url: String,
    pub replicas: Vec<Replica>,
    pub shutdown: Shutdown,
    _trigger: Trigger,
    _guard: kubeclaw_test_support::Guard,
}

/// One attached session: its token, local id and the receiving end of its stream.
pub struct Attached {
    pub token: Arc<CancellationToken>,
    pub local: SessionId,
    pub rx: mpsc::Receiver<Result<CoordinatorMsg, Status>>,
}

/// Instances c1 and c2 store [`HASH`]; a live watch severs sessions that attach with any other hash.
/// `n` replicas over one fresh database with channel instances `c1` and `c2`; every watch runs with `poll`.
pub async fn world(n: usize, poll: Duration) -> World {
    let (url, guard) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    insert_channel(&pool, "c1", "none").await;
    insert_channel(&pool, "c2", "none").await;
    for instance in ["c1", "c2"] {
        load_or_create_conversation(&pool, instance, REF)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE channel_instance SET credential_ref = $1")
        .bind(HASH)
        .execute(&pool)
        .await
        .unwrap();
    let (trigger, shutdown) = Shutdown::channel();
    let mut replicas = Vec::new();
    for _ in 0..n {
        replicas.push(replica(&pool, &url, poll, &shutdown).await);
    }
    World {
        pool,
        url,
        replicas,
        shutdown,
        _trigger: trigger,
        _guard: guard,
    }
}

pub async fn replica(pool: &PgPool, url: &str, poll: Duration, shutdown: &Shutdown) -> Replica {
    let id = Uuid::new_v4();
    register_replica(
        pool,
        &NewInstance {
            id,
            pod_name: "p".into(),
            pod_ip: "10.0.0.7".into(),
            gateway_port: 1,
            admin_port: 2,
            grpc_port: 3,
            tls: false,
            binary_version: "0.1.0".into(),
            schema_version: 117,
            mode: "active".into(),
        },
    )
    .await
    .unwrap();
    let registry = Arc::new(ConnectionRegistry::new());
    let presence = SessionPresence::new(pool.clone(), id);
    registry.set_presence(presence.clone());
    let bus = SignalBus::new();
    bus.spawn(url.to_string(), shutdown.clone());
    let watch = SessionWatch::new(
        pool.clone(),
        registry.clone(),
        presence.clone(),
        bus.clone(),
        poll,
        shutdown.clone(),
    );
    watch.spawn();
    // The wiring's redelivery hook: a sent End clears the schedule's `pending_delivery` that names its turn.
    let hook_pool = pool.clone();
    registry.set_on_redelivered(Arc::new(move |turn_id: &str| {
        let (pool, turn_id) = (hook_pool.clone(), turn_id.to_string());
        tokio::spawn(async move {
            let _ =
                kubeclaw_store::schedule::clear_pending_delivery_by_last_turn_id(&pool, &turn_id)
                    .await;
        });
    }));
    let active = ActiveOutbound::new(pool.clone(), id, registry.clone(), presence.clone());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    sink.set_pool(pool.clone());
    sink.set_active(active.clone());
    Replica {
        id,
        registry,
        presence,
        watch,
        bus,
        active,
        sink,
    }
}

impl Replica {
    /// Attaches a session of `instance` through the same helper the Session handler uses.
    pub async fn attach(&self, instance: &str, features: Features) -> Attached {
        self.attach_as(instance, features, HASH).await
    }

    /// [`Self::attach`] for a session that proved the credential hash `hash`.
    pub async fn attach_as(&self, instance: &str, features: Features, hash: &str) -> Attached {
        self.attach_sized(instance, features, hash, 16).await
    }

    /// [`Self::attach_as`] with a session channel of `capacity` frames (a small one fills up when the test does not read it).
    pub async fn attach_sized(
        &self,
        instance: &str,
        features: Features,
        hash: &str,
        capacity: usize,
    ) -> Attached {
        let (tx, rx) = mpsc::channel(capacity);
        self.registry.set_instance_acks(instance, features.acks);
        let (token, local) = attach_registered(&self.registry, &tx, instance, features, hash)
            .await
            .expect("the attach registers");
        Attached { token, local, rx }
    }
}

/// Makes the replica's row look dead (silent for 20 s).
pub async fn make_dead(pool: &PgPool, id: Uuid) {
    sqlx::query("UPDATE coordinator_instance SET last_seen_at = now() - interval '20 seconds' WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

/// Polls `f` until it is true or [`WITHIN`] passes.
pub async fn until<F: std::future::Future<Output = bool>>(what: &str, mut f: impl FnMut() -> F) {
    let end = tokio::time::Instant::now() + WITHIN;
    while tokio::time::Instant::now() < end {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

impl World {
    /// Sets the cached `acks` flag of `instance` on every replica (production refreshes it from the table).
    pub fn set_acks(&self, instance: &str, acks: bool) {
        for r in &self.replicas {
            r.registry.set_instance_acks(instance, acks);
        }
    }
}

impl Attached {
    /// What the adapter received since the last call, in order, as `kind:turn` labels.
    pub fn received(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(frame) = self.rx.try_recv() {
            out.push(label(&frame.expect("no stream error")));
        }
        out
    }
}

/// `start:t1`, `end:t1`, `chunk:t1`, `approval_request`, ...
pub fn label(msg: &CoordinatorMsg) -> String {
    match msg.payload.as_ref().expect("a payload") {
        Payload::OutboundStart(m) => format!("start:{}", m.turn_id),
        Payload::OutboundEnd(m) => format!("end:{}", m.turn_id),
        Payload::OutboundChunk(m) => format!("chunk:{}", m.turn_id),
        Payload::Presence(m) => format!("presence:{}", m.turn_id),
        Payload::Redact(_) => "redact".into(),
        Payload::Registered(_) => "registered".into(),
        Payload::ApprovalRequest(_) => "approval_request".into(),
        Payload::ApprovalResolved(_) => "approval_resolved".into(),
        Payload::ToolActivityEvent(_) => "tool_activity".into(),
        Payload::ThinkingDelta(_) => "thinking".into(),
    }
}
