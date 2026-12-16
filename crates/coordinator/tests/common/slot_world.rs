//! Fixtures of the conversation-slot tests (`conversation_slots.rs`, `conversation_stop.rs`; HA R7 Task 4): one database, one channel
//! instance, and any number of coordinator "replicas" (`Node`s) on it, each with its own `TurnControl`, signal bus and `ChannelService`
//! served on a loopback port. The model is [`HoldLlm`]: it records which message each call answers, how many calls run at once, and
//! holds every call until the test releases it. Included with `#[path]`, so it is not a test target.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kubeclaw_broker::shutdown::{Shutdown, Trigger};
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, StreamEvent};
use kubeclaw_coordinator::signal_bus::SignalBus;
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::turn::db_slots::DbSlots;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{ConnectionRegistry, LlmProvider, RegistryOutboundSink};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, Control, ConversationKind, CoordinatorMsg, Features,
    Inbound, OutboundEnd, OutboundStart, Register,
};
use sqlx::PgPool;
use tokio::sync::{mpsc, Semaphore};
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;
use uuid::Uuid;

use super::common;

pub const ALICE_NATIVE: &str = "alice-native";
pub const BOB_NATIVE: &str = "bob-native";
pub const WITHIN: Duration = Duration::from_secs(30);

/// A model that holds every call until [`HoldLlm::release`] gives it a permit.
pub struct HoldLlm {
    gate: Semaphore,
    started: Mutex<Vec<String>>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    panic_next: std::sync::atomic::AtomicBool,
}

impl HoldLlm {
    pub fn new() -> Arc<HoldLlm> {
        Arc::new(HoldLlm {
            gate: Semaphore::new(0),
            started: Mutex::new(Vec::new()),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            panic_next: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The next call panics (a panicking turn).
    pub fn panic_next(&self) {
        self.panic_next.store(true, Ordering::SeqCst);
    }

    /// Lets `n` more calls finish.
    pub fn release(&self, n: usize) {
        self.gate.add_permits(n);
    }

    /// The message of each call that has started, in start order (the last user message of the request, as JSON text).
    pub fn started(&self) -> Vec<String> {
        self.started.lock().unwrap().clone()
    }

    pub fn max_in_flight(&self) -> usize {
        self.max_in_flight.load(Ordering::SeqCst)
    }

    /// Polls until `n` calls have started.
    pub async fn wait_started(&self, n: usize) {
        until(&format!("{n} model calls start"), || async {
            self.started.lock().unwrap().len() >= n
        })
        .await;
    }
}

#[async_trait::async_trait]
impl LlmProvider for HoldLlm {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let last = req
            .messages
            .last()
            .map(|m| m.content.to_string())
            .unwrap_or_default();
        if self.panic_next.swap(false, Ordering::SeqCst) {
            panic!("the model panicked (a test)");
        }
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        self.started.lock().unwrap().push(last);
        let permit = self.gate.acquire().await.expect("the gate stays open");
        permit.forget();
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        Ok(Box::pin(futures::stream::iter(vec![
            Ok(StreamEvent::TextDelta("held reply".to_string())),
            Ok(StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            }),
        ])))
    }
}

pub async fn until<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + WITHIN;
    while !f().await {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A database with one channel instance (`verification = none`), two linked users and the shared model.
pub struct World {
    pub url: String,
    pub pool: PgPool,
    pub instance: String,
    pub cred: String,
    pub alice: Uuid,
    pub bob: Uuid,
    pub llm: Arc<HoldLlm>,
    _g: kubeclaw_test_support::Guard,
}

impl World {
    pub async fn new() -> World {
        let (url, g) = kubeclaw_test_support::fresh_db_url().await;
        let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
        let instance = format!("cs-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let cred = format!("cred-{instance}");
        sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)")
            .bind(format!("{instance}-type")).bind(format!("registry.example/chan@sha256:{}", "0".repeat(64))).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3)")
            .bind(&instance).bind(format!("{instance}-type")).bind(kubeclaw_store::registry::hash_credential(&cred)).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES (NULL, $1, 'llm_turn', 1000.0, 1000.0, 1.0, now())")
            .bind(&instance).execute(&pool).await.unwrap();
        let mut ids = Vec::new();
        for (name, native) in [("alice", ALICE_NATIVE), ("bob", BOB_NATIVE)] {
            let id: Uuid = sqlx::query_scalar(
                r#"INSERT INTO "user" (username, status) VALUES ($1, 'active') RETURNING id"#,
            )
            .bind(name)
            .fetch_one(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
                .bind(format!("channel:{instance}"))
                .bind(native)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            kubeclaw_test_support::fixtures::grant_role(&pool, "user", &id.to_string(), "tool:*")
                .await;
            ids.push(id);
        }
        World {
            url,
            pool,
            instance,
            cred,
            alice: ids[0],
            bob: ids[1],
            llm: HoldLlm::new(),
            _g: g,
        }
    }

    /// A coordinator replica on the shared database. `active` gives it the database slot waiter (active mode); without it the replica
    /// runs the single-mode in-memory slot.
    pub async fn node(&self, active: bool) -> Node {
        Node::start(self, active, Duration::from_millis(250)).await
    }

    /// [`node`](Self::node) with the slot waiter's own poll chosen (a long one leaves a waiter to the signals and `wake_all`).
    pub async fn node_with_poll(&self, active: bool, poll: Duration) -> Node {
        Node::start(self, active, poll).await
    }

    /// Registers `id` as a live replica (a fresh `coordinator_instance` row), so recovery does not count its turns as a dead owner's.
    pub async fn register_alive(&self, id: Uuid) {
        sqlx::query(
            "INSERT INTO coordinator_instance (id, pod_name, pod_ip, gateway_port, admin_port, grpc_port, tls, binary_version, schema_version, mode) \
             VALUES ($1, 'p', '10.0.0.1', 1, 2, 3, false, '0.1.0', 1, 'active')",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    pub async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.pool).await.unwrap()
    }

    pub async fn seen_count(&self) -> i64 {
        self.count("SELECT count(*) FROM inbound_seen").await
    }

    /// `(id, state, end_reason)` of every inbound row of `conversation`, oldest first by `queue_seq`.
    pub async fn rows(&self, conversation: &str) -> Vec<(Uuid, String, Option<String>)> {
        sqlx::query_as(
            "SELECT id, state, end_reason FROM turn WHERE conversation_ref = $1 ORDER BY queue_seq",
        )
        .bind(conversation)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    pub async fn running_rows(&self, conversation: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM turn WHERE conversation_ref = $1 AND state = 'running'",
        )
        .bind(conversation)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    /// Polls until a row of `conversation` with the given dedupe-free `queue` count of `queued` rows exists.
    pub async fn wait_queued(&self, conversation: &str, n: i64) {
        until(&format!("{n} queued rows of {conversation}"), || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM turn WHERE conversation_ref = $1 AND state = 'queued'",
            )
            .bind(conversation)
            .fetch_one(&self.pool)
            .await
            .unwrap()
                == n
        })
        .await;
    }
}

/// One replica: its own control, bus, waiter and channel service.
pub struct Node {
    pub id: Uuid,
    pub deps: Arc<TurnDeps>,
    pub control: Arc<TurnControl>,
    pub slots: Option<Arc<DbSlots>>,
    pub bus: Arc<SignalBus>,
    pub sink: Arc<RegistryOutboundSink>,
    pub registry: Arc<ConnectionRegistry>,
    instance: String,
    addr: SocketAddr,
    cred: String,
    tx: mpsc::Sender<ChannelMsg>,
    frames: Arc<Mutex<Vec<CoordinatorMsg>>>,
    _trigger: Trigger,
}

impl Node {
    async fn start(w: &World, active: bool, poll: Duration) -> Node {
        let id = Uuid::new_v4();
        let (trigger, shutdown) = Shutdown::channel();
        let bus = SignalBus::new();
        bus.spawn(w.url.clone(), shutdown.clone());
        until("the bus connects", || async { bus.connected() }).await;
        let slots = active.then(|| DbSlots::new(w.pool.clone(), &bus, poll, shutdown));
        let control = Arc::new(match &slots {
            Some(s) => TurnControl::default().with_db_slots(s.clone(), id),
            None => TurnControl::default(),
        });
        let registry = Arc::new(ConnectionRegistry::new());
        let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
        let deps = Arc::new(TurnDeps {
            llm: w.llm.clone(),
            outbound: sink.clone(),
            turn_control: control.clone(),
            background: Arc::new(
                kubeclaw_coordinator::task::background::BackgroundJobs::new(
                    kubeclaw_coordinator::config::BackgroundConfig::default(),
                )
                .with_instance_id(id),
            ),
            ..common::test_deps(w.pool.clone())
        });
        let service = ChannelServiceImpl::new(registry.clone(), deps.clone(), sink.clone());
        let addr = serve(service).await;
        let (tx, mut stream) = connect(addr, &w.instance, &w.cred).await;
        let frames = Arc::new(Mutex::new(Vec::new()));
        let sink_frames = frames.clone();
        tokio::spawn(async move {
            while let Ok(Some(m)) = stream.message().await {
                sink_frames.lock().unwrap().push(m);
            }
        });
        Node {
            id,
            deps,
            control,
            slots,
            bus,
            sink,
            registry,
            instance: w.instance.clone(),
            addr,
            cred: w.cred.clone(),
            tx,
            frames,
            _trigger: trigger,
        }
    }

    pub fn inbound(native: &str, conversation: &str, key: &str, text: &str) -> Inbound {
        Inbound {
            conversation_ref: conversation.into(),
            native_identity: native.into(),
            text: text.into(),
            idempotency_key: key.into(),
            conversation_kind: ConversationKind::Direct as i32,
            ..Default::default()
        }
    }

    pub async fn send(&self, i: Inbound) {
        self.tx
            .send(ChannelMsg {
                payload: Some(channel_msg::Payload::Inbound(i)),
            })
            .await
            .unwrap();
    }

    /// Sends a message and returns its turn id, learned from its Start (matched by the idempotency key).
    pub async fn say(&self, native: &str, conversation: &str, key: &str, text: &str) -> String {
        self.send(Self::inbound(native, conversation, key, text))
            .await;
        self.start_of(key).await.turn_id
    }

    /// `/stop` (a CANCEL control) of `native` in `conversation`; returns its own turn id.
    pub async fn stop(&self, native: &str, conversation: &str, key: &str) -> String {
        let mut i = Self::inbound(native, conversation, key, "");
        i.control = Control::Cancel as i32;
        self.send(i).await;
        self.start_of(key).await.turn_id
    }

    pub async fn start_of(&self, key: &str) -> OutboundStart {
        let deadline = Instant::now() + WITHIN;
        loop {
            if let Some(s) = self.starts().into_iter().find(|s| s.idempotency_key == key) {
                return s;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the Start of {key}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn starts(&self) -> Vec<OutboundStart> {
        self.frames
            .lock()
            .unwrap()
            .iter()
            .filter_map(|m| match &m.payload {
                Some(coordinator_msg::Payload::OutboundStart(s)) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn ends(&self) -> Vec<OutboundEnd> {
        self.frames
            .lock()
            .unwrap()
            .iter()
            .filter_map(|m| match &m.payload {
                Some(coordinator_msg::Payload::OutboundEnd(e)) => Some(e.clone()),
                _ => None,
            })
            .collect()
    }

    pub async fn end_of(&self, turn_id: &str) -> OutboundEnd {
        let deadline = Instant::now() + WITHIN;
        loop {
            if let Some(e) = self.ends().into_iter().find(|e| e.turn_id == turn_id) {
                return e;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the End of {turn_id}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn instance(&self) -> &str {
        &self.instance
    }

    /// Opens one more `Session` stream to this replica: the status it was refused with, or the open stream.
    pub async fn open_session(
        &self,
    ) -> Result<(mpsc::Sender<ChannelMsg>, tonic::Streaming<CoordinatorMsg>), Box<tonic::Status>>
    {
        try_connect(self.addr, &self.instance, &self.cred).await
    }
}

pub fn error_code(e: &OutboundEnd) -> Option<String> {
    e.error.as_ref().map(|er| er.code.clone())
}

async fn serve(service: ChannelServiceImpl) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        Server::builder()
            .add_service(ChannelServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    addr
}

async fn connect(
    addr: SocketAddr,
    instance: &str,
    cred: &str,
) -> (mpsc::Sender<ChannelMsg>, tonic::Streaming<CoordinatorMsg>) {
    try_connect(addr, instance, cred).await.unwrap()
}

async fn try_connect(
    addr: SocketAddr,
    instance: &str,
    cred: &str,
) -> Result<(mpsc::Sender<ChannelMsg>, tonic::Streaming<CoordinatorMsg>), Box<tonic::Status>> {
    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(32);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance.into(),
            channel_type: format!("{instance}-type"),
            version: "0.0.0".into(),
            features: Some(Features {
                max_message_bytes: 65_536,
                ..Default::default()
            }),
        })),
    })
    .await
    .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from(cred).unwrap());
    Ok((
        tx,
        client.session(req).await.map_err(Box::new)?.into_inner(),
    ))
}
