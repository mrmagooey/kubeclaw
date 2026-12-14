//! Fixtures of the active/active outbound tests (HA R9): one database, a few coordinator "replicas" on it, each with its own registry,
//! session presence, signal bus (listening on the real database) and session watch. Included with `#[path]`, so it is not a test target.
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::shutdown::{Shutdown, Trigger};
use kubeclaw_coordinator::channel::presence::{attach_registered, SessionPresence};
use kubeclaw_coordinator::channel::registry::SessionId;
use kubeclaw_coordinator::channel::session_watch::SessionWatch;
use kubeclaw_coordinator::signal_bus::SignalBus;
use kubeclaw_coordinator::ConnectionRegistry;
use kubeclaw_proto::channel::{CoordinatorMsg, Features};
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

pub struct Replica {
    pub id: Uuid,
    pub registry: Arc<ConnectionRegistry>,
    pub presence: Arc<SessionPresence>,
    pub watch: Arc<SessionWatch>,
    pub bus: Arc<SignalBus>,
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

async fn replica(pool: &PgPool, url: &str, poll: Duration, shutdown: &Shutdown) -> Replica {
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
    Replica {
        id,
        registry,
        presence,
        watch,
        bus,
    }
}

impl Replica {
    /// Attaches a session of `instance` through the same helper the Session handler uses.
    pub async fn attach(&self, instance: &str, features: Features) -> Attached {
        self.attach_as(instance, features, HASH).await
    }

    /// [`Self::attach`] for a session that proved the credential hash `hash`.
    pub async fn attach_as(&self, instance: &str, features: Features, hash: &str) -> Attached {
        let (tx, rx) = mpsc::channel(16);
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
