//! Durable turns at the `serve` level (docs/specs/2026-11-30-v2-durable-turns.md T9, T15, T16 (i)): ONE test (one `serve` per process:
//! the loop registry and the shutting-down flag are process-global; see `server_serve.rs`).
//!
//! 1. A dead owner's running row exists before `serve` starts: startup recovery (before the gRPC listener serves) ends it
//!    `interrupted` and buffers its End, which the adapter receives when it connects.
//! 2. The `turn_recovery` and `turn_lease` loops are running.
//! 3. A turn blocked in the model, then shutdown: after `serve` returns the row is still `running` but its lease is released
//!    (`lease_until <= now()`), and a second process's recovery pass ends it `interrupted` at once.

mod common;
#[path = "common/server_world.rs"]
mod server_world;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_broker::Catalog;
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer;
use kubeclaw_coordinator::server::{serve, BoundAddrs};
use kubeclaw_coordinator::turn::durable::{inbound_row, InboundTurnPayload};
use kubeclaw_coordinator::turn::recovery::{recover_pass, Recovery, RESTARTED_CODE};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, Features, Inbound, Register,
};
use kubeclaw_store::turn::{self as turn_store, EndReason, TurnState};
use server_world::{config, wiring_with_llm};
use sqlx::PgPool;
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::Request;
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(30);
const CRED: &str = "cred";

fn loop_running(name: &str) -> bool {
    let mut text = String::new();
    kubeclaw_coordinator::supervise::render(&mut text);
    text.contains(&format!("kubeclaw_loop_running{{loop=\"{name}\"}} 1"))
}

async fn until<F: std::future::Future<Output = bool>>(what: &str, mut f: impl FnMut() -> F) {
    let deadline = Instant::now() + WAIT;
    while !f().await {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn connect(
    addr: std::net::SocketAddr,
    instance: &str,
) -> (mpsc::Sender<ChannelMsg>, tonic::Streaming<CoordinatorMsg>) {
    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance.to_string(),
            channel_type: format!("{instance}-type"),
            version: "0.0.0".to_string(),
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
        .insert(CRED_HEADER, MetadataValue::try_from(CRED).unwrap());
    let mut stream = client.session(req).await.unwrap().into_inner();
    let first = tokio::time::timeout(WAIT, stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(first.payload, Some(coordinator_msg::Payload::Registered(_))),
        "{first:?}"
    );
    (tx, stream)
}

async fn insert_instance_and_user(pool: &PgPool, id: &str) -> Uuid {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3)")
        .bind(id)
        .bind(&ty)
        .bind(kubeclaw_store::registry::hash_credential(CRED))
        .execute(pool)
        .await
        .unwrap();
    let user = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(user)
        .bind(format!("user-{user}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO identity (provider, subject, user_id) VALUES ($1, 'alice-native', $2)",
    )
    .bind(format!("channel:{id}"))
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    user
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn startup_recovery_runs_before_serving_and_shutdown_releases_the_turn_leases() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user = insert_instance_and_user(&pool, "chan-s").await;

    // A dead owner's running row, there before `serve` starts.
    let dead_turn = Uuid::new_v4();
    let dead_owner = Uuid::new_v4();
    let payload = InboundTurnPayload {
        owner_principal: user,
        owner_anon_subject: None,
        principal: user,
        idem: None,
        text: String::new(),
        attachments: vec![],
        weak_sender: None,
        direct: false,
        native_identity: "alice-native".into(),
        conversation_kind: 0,
        native_message_id: String::new(),
        claim: true,
        verified_hash: String::new(),
    };
    let row = inbound_row(dead_owner, dead_turn, "chan-s", "conv-dead", user, &payload);
    let mut tx = pool.begin().await.unwrap();
    turn_store::admit_inbound_turn(&mut tx, "chan-s", None, &row, true)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("UPDATE turn SET lease_until = now() - interval '10 seconds' WHERE id = $1")
        .bind(dead_turn)
        .execute(&pool)
        .await
        .unwrap();

    let mut cfg = config();
    cfg.gateway_bind = "127.0.0.1:0".parse().unwrap();
    cfg.metrics_bind = Some("127.0.0.1:0".parse().unwrap());
    cfg.admin_bind = "127.0.0.1:0".parse().unwrap();
    cfg.blob_bind = "127.0.0.1:0".parse().unwrap();
    cfg.grpc_bind = "127.0.0.1:0".parse().unwrap();
    let (llm, mut started, _release) = common::gated();
    let w = wiring_with_llm(
        pool.clone(),
        cfg,
        Catalog::default(),
        FakeTokenReviewer::trusting(),
        llm,
    )
    .await
    .unwrap();
    let instance = w.deps.background.instance_id();

    let (trigger, shutdown) = Shutdown::channel();
    let (btx, mut brx) = watch::channel(BoundAddrs::default());
    let server = tokio::spawn(serve(
        w,
        shutdown,
        Arc::new(AtomicBool::new(false)),
        Some(btx),
    ));
    let bound = tokio::time::timeout(
        WAIT,
        brx.wait_for(|b| {
            b.grpc.is_some() && b.admin.is_some() && b.blob.is_some() && b.gateway.is_some()
        }),
    )
    .await
    .expect("listeners bound")
    .unwrap()
    .to_owned();
    let grpc = bound.grpc.unwrap();

    // 1. Startup recovery's phase 1 settled the dead owner's row before the gRPC listener served; its End is sent by phase 2, which runs
    //    in the background (turn resume spec 7), so the End path taking it (`end_routed_at`) is awaited, not assumed.
    let r = turn_store::get(&pool, dead_turn).await.unwrap().unwrap();
    assert_eq!(
        (r.state, r.end_reason),
        (TurnState::Ended, Some(EndReason::Interrupted)),
        "{r:?}"
    );
    until(
        "the End of the dead owner's row was handed to the End path",
        || async {
            turn_store::get(&pool, dead_turn)
                .await
                .unwrap()
                .unwrap()
                .end_routed_at
                .is_some()
        },
    )
    .await;
    let (tx, mut stream) = connect(grpc, "chan-s").await;
    let end = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(coordinator_msg::Payload::OutboundEnd(e)) =
                stream.message().await.unwrap().unwrap().payload
            {
                return e;
            }
        }
    })
    .await
    .expect("the buffered End reaches the adapter on attach");
    assert_eq!(end.turn_id, dead_turn.to_string());
    assert_eq!(end.error.unwrap().code, RESTARTED_CODE);

    // 2. The loops run.
    until("turn_recovery and turn_lease running", || async {
        loop_running("turn_recovery") && loop_running("turn_lease")
    })
    .await;

    // 3. A turn blocked in the model.
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-live".into(),
            native_identity: "alice-native".into(),
            text: "block here".into(),
            idempotency_key: "k-live".into(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    assert_eq!(
        tokio::time::timeout(WAIT, started.recv()).await.unwrap(),
        Some(1),
        "the model call started"
    );
    let live: Uuid = sqlx::query_scalar("SELECT id FROM turn WHERE conversation_ref = 'conv-live'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let r = turn_store::get(&pool, live).await.unwrap().unwrap();
    assert_eq!((r.state, r.owner_instance), (TurnState::Running, instance));
    let leased = |pool: PgPool| async move {
        sqlx::query_scalar::<_, bool>("SELECT lease_until > now() FROM turn WHERE id = $1")
            .bind(live)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert!(
        leased(pool.clone()).await,
        "a running turn holds a live lease"
    );

    // Shutdown: `serve` drains and returns; the turn is cut with no End, but its lease is released.
    trigger.fire();
    tokio::time::timeout(Duration::from_secs(60), server)
        .await
        .expect("serve returned")
        .unwrap()
        .unwrap();
    let r = turn_store::get(&pool, live).await.unwrap().unwrap();
    assert_eq!(
        r.state,
        TurnState::Running,
        "the cut turn is left for the next process: {r:?}"
    );
    assert!(
        !leased(pool.clone()).await,
        "release_leases ran at the end of serve: {r:?}"
    );

    // The next process recovers it at once, without waiting a lease.
    let next = {
        use kubeclaw_coordinator::{ConnectionRegistry, RegistryOutboundSink};
        let registry = Arc::new(ConnectionRegistry::new());
        let sink = Arc::new(RegistryOutboundSink::new(registry));
        sink.set_pool(pool.clone());
        let deps = Arc::new(kubeclaw_coordinator::TurnDeps {
            outbound: sink.clone(),
            ..common::test_deps(pool.clone())
        });
        assert_ne!(deps.background.instance_id(), instance);
        Recovery::new(deps, sink, Duration::from_secs(900))
    };
    let counts = recover_pass(&next).await.unwrap();
    assert_eq!(counts.interrupted, 1, "{counts:?}");
    let r = turn_store::get(&pool, live).await.unwrap().unwrap();
    assert_eq!(
        (r.state, r.end_reason),
        (TurnState::Ended, Some(EndReason::Interrupted)),
        "{r:?}"
    );
}
