//! Process-level split-brain tests (HA R2, Task 6): two REAL `kubeclaw-coordinator` binaries on one database, one of them frozen with
//! SIGSTOP while the other takes its turn over, then thawed with SIGCONT. The model is a stub Anthropic server in this process: its first
//! request is held open until released, every later one is answered at once.
//!
//! B takes the turn through R1's active startup pass: `claim_all` is false in active mode, so the pass claims LAPSED rows only
//! (`claim_lapsed_excluding`) and the startup branch of `settle_row` resumes a lapsed `running` row under the same id (R3 is not needed).
//! The test backdates the turn's lease by SQL instead of waiting 60 s. Nothing sleeps on timing: every wait polls a table, a route or a metric.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::binary::{http_get, Coordinator};
use common::llm_stub::LlmStub;
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, Features, Inbound, Register,
};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::Request;
use uuid::Uuid;

const START: Duration = Duration::from_secs(60);
const CRED: &str = "cred";
const COMPLETED: &str = "kubeclaw_turns_total{kind=\"inbound\",outcome=\"completed\"}";
const FENCED: &str = "kubeclaw_turns_total{kind=\"inbound\",outcome=\"fenced\"}";

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn until<T, F, Fut>(what: &str, mut f: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = Instant::now() + START;
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The adapter side of one gRPC session: the sender, and every `OutboundEnd` turn id the coordinator sent on it.
struct Adapter {
    tx: mpsc::Sender<ChannelMsg>,
    ends: Arc<Mutex<Vec<String>>>,
}

async fn connect(grpc: &str, instance: &str) -> Adapter {
    let mut client = ChannelServiceClient::connect(format!("http://{grpc}"))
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
    let mut stream: tonic::Streaming<CoordinatorMsg> =
        client.session(req).await.unwrap().into_inner();
    let first = tokio::time::timeout(START, stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(first.payload, Some(coordinator_msg::Payload::Registered(_))),
        "{first:?}"
    );
    let ends = Arc::new(Mutex::new(Vec::new()));
    let sink = ends.clone();
    tokio::spawn(async move {
        while let Ok(Some(m)) = stream.message().await {
            if let Some(coordinator_msg::Payload::OutboundEnd(e)) = m.payload {
                sink.lock().unwrap().push(e.turn_id);
            }
        }
    });
    Adapter { tx, ends }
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

async fn send_inbound(a: &Adapter) {
    a.tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".into(),
            native_identity: "alice-native".into(),
            text: "hello".into(),
            idempotency_key: "k-1".into(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
}

/// `(state, end_reason, owner_instance, execution, resume_count)` of the one turn row, once it exists.
type Facts = (String, Option<String>, Uuid, i32, i32);

async fn facts(pool: &PgPool) -> Option<(Uuid, Facts)> {
    sqlx::query_as::<_, (Uuid, String, Option<String>, Uuid, i32, i32)>(
        "SELECT id, state, end_reason, owner_instance, execution, resume_count FROM turn ORDER BY created_at LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .unwrap()
    .map(|(id, s, e, o, x, r)| (id, (s, e, o, x, r)))
}

/// Everything about the turn except the lease, which the owner's renewals legitimately move.
async fn turn_snapshot(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT (to_jsonb(t) - 'lease_until')::text FROM turn t WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn message_snapshot(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT to_jsonb(m)::text FROM message m ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn usage_rows(pool: &PgPool, id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM llm_usage WHERE turn_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn replica_id(pool: &PgPool, port: &str) -> Uuid {
    let port: i32 = port.rsplit(':').next().unwrap().parse().unwrap();
    until("the replica's coordinator_instance row", || async {
        sqlx::query_scalar("SELECT id FROM coordinator_instance WHERE grpc_port = $1")
            .bind(port)
            .fetch_optional(pool)
            .await
            .unwrap()
    })
    .await
}

/// Replica environment: the stub as the model.
fn stub_env(stub: &LlmStub) -> Vec<(&'static str, String)> {
    vec![("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", stub.base_url())]
}

fn launch(url: &str, env: &[(&'static str, String)]) -> Coordinator {
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    Coordinator::launch_active_with(url, &env)
}

/// A started turn on replica A held in the model: `(adapter, turn id, A's id)`.
async fn start_turn(pool: &PgPool, a: &mut Coordinator, stub: &LlmStub) -> (Adapter, Uuid, Uuid) {
    a.wait_ready(START);
    insert_instance_and_user(pool, "chan-f").await;
    let adapter = connect(&a.grpc, "chan-f").await;
    send_inbound(&adapter).await;
    stub.wait_calls(1).await;
    let a_id = replica_id(pool, &a.grpc).await;
    let (turn, f) = until("the running turn row", || async { facts(pool).await }).await;
    assert_eq!(f, ("running".into(), None, a_id, 0, 0), "{f:?}");
    (adapter, turn, a_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_thawed_after_takeover_is_fenced_and_the_peers_turn_completes_once() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let stub = LlmStub::start().await;
    let env = stub_env(&stub);
    let mut a = launch(&url, &env);
    let (adapter, turn, _a_id) = start_turn(&pool, &mut a, &stub).await;

    // A freezes; its lease lapses (this replaces waiting 60 s); B starts and its startup pass takes the turn over.
    a.sigstop();
    sqlx::query("UPDATE turn SET lease_until = now() - interval '1 second' WHERE id = $1")
        .bind(turn)
        .execute(&pool)
        .await
        .unwrap();
    let mut b = launch(&url, &env);
    b.wait_ready(START);
    let b_id = replica_id(&pool, &b.grpc).await;
    until("B completes the resumed turn", || async {
        let (_, f) = facts(&pool).await?;
        (f == ("ended".into(), Some("completed".into()), b_id, 1, 1)).then_some(())
    })
    .await;
    assert_eq!(stub.calls(), 2, "A's held call and B's one resumed call");
    let turn_before = turn_snapshot(&pool, turn).await;
    let messages_before = message_snapshot(&pool).await;
    let usage_before = usage_rows(&pool, turn).await;

    // The held call finishes and A thaws. A reaches `Fenced` by EITHER path, and both are accepted: its lease loop finds the row held
    // elsewhere (reason `lease_lost`/`fenced` on the "turn fenced" line), or a guarded store write is rejected (same line, reason
    // `fenced`, or the sink's "a fenced turn's End was not ..." lines). Which one wins is a race; the deterministic write rejection is
    // pinned in-process (`a_guarded_write_rejects_after_takeover_when_self_stop_and_renewals_are_off`). The log shows which happened.
    stub.release_first();
    a.sigcont();
    until("A counts the execution as fenced", || async {
        (a.metric(FENCED) == Some(1.0)).then_some(())
    })
    .await;
    let until_t = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until_t {
        assert_eq!(
            turn_snapshot(&pool, turn).await,
            turn_before,
            "A's writes changed the turn row\nA:\n{}\nB:\n{}",
            a.log(),
            b.log()
        );
        assert_eq!(
            message_snapshot(&pool).await,
            messages_before,
            "A's writes changed the transcript\nA:\n{}\nB:\n{}",
            a.log(),
            b.log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let log = a.log();
    let path = log
        .lines()
        .find(|l| l.contains("turn fenced") || l.contains("a fenced turn's End was not"))
        .unwrap_or_else(|| panic!("A's log shows no fence line\n{log}"));
    eprintln!("A's fence path: {path}");
    assert_eq!(stub.calls(), 2, "A made no extra model call after the thaw");
    // Usage is exempt from fencing (the tokens were spent): A's in-flight row may land, so it is reported rather than pinned.
    eprintln!(
        "llm_usage rows for the turn: before release {usage_before}, after {}",
        usage_rows(&pool, turn).await
    );
    assert!(a.exited().is_none(), "A is still alive\n{}", a.log());
    assert_eq!(http_get(&a.blob, "/readyz").map(|r| r.0), Some(200));
    assert!(
        a.metric(COMPLETED).unwrap_or(0.0) == 0.0,
        "A completed nothing\n{}",
        a.log()
    );
    assert!(
        adapter.ends.lock().unwrap().is_empty(),
        "A's adapter got an End: {:?}",
        adapter.ends.lock().unwrap()
    );
    assert_eq!(
        b.metric(COMPLETED),
        Some(1.0),
        "B completed the turn exactly once\n{}",
        b.log()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_frozen_briefly_resumes_its_own_turn_and_nothing_is_fenced() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let stub = LlmStub::start().await;
    let env = stub_env(&stub);
    let mut a = launch(&url, &env);
    let (_adapter, _turn, a_id) = start_turn(&pool, &mut a, &stub).await;

    // Well under the 40 s self-stop threshold.
    a.sigstop();
    tokio::time::sleep(Duration::from_secs(3)).await;
    a.sigcont();
    stub.release_first();
    until("A completes its own turn", || async {
        let (_, f) = facts(&pool).await?;
        (f == ("ended".into(), Some("completed".into()), a_id, 0, 0)).then_some(())
    })
    .await;
    assert_eq!(stub.calls(), 1);
    until("A records the completed outcome", || async {
        (a.metric(COMPLETED) == Some(1.0)).then_some(())
    })
    .await;
    assert!(a.metric(FENCED).unwrap_or(0.0) == 0.0, "{}", a.log());
}
