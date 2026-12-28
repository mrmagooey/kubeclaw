//! Credential revocation across replicas and the re-check of a directly admitted inbound (HA R9 Task 3).
//!
//! The revoke half: rotate and delete go through the store (which bumps `credential_generation` and notifies `kc_revoke` in the same
//! transaction); every replica's `SessionWatch` re-reads the stored hashes of its local instances on the notify, on a resync and on
//! the poll, and severs the sessions that proved another credential. The inbound half runs in both coordinator modes: a message
//! admitted on a session whose credential is no longer current is refused with the coded End `session_revoked` and consumes nothing.
mod common;
#[path = "common/outbound_world.rs"]
mod outbound_world;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::{channel_server, ChannelServiceImpl, SESSION_REVOKED_CODE};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{ConnectionRegistry, FakeJobRunner, FakeLlm, RegistryOutboundSink};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, Features, Inbound, OutboundEnd,
    Register,
};
use kubeclaw_store::channel_session::exists;
use kubeclaw_store::registry::{
    delete_channel_instance, hash_credential, rotate_channel_instance_credential,
};
use outbound_world::{world, Replica, World};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;

const POLL: Duration = Duration::from_millis(500);
const H1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222222222222222222222222222";

async fn set_credential(pool: &PgPool, hash: &str) {
    sqlx::query("UPDATE channel_instance SET credential_ref = $1 WHERE id = 'c1'")
        .bind(hash)
        .execute(pool)
        .await
        .unwrap();
}

async fn stored_hash(pool: &PgPool) -> String {
    kubeclaw_store::registry::credential_states(pool, &["c1".to_string()])
        .await
        .unwrap()
        .remove(0)
        .1
        .unwrap()
}

/// What `admin/channel_instance_routes.rs` does after the store commit: the local fast path.
fn local_revoke(r: &Replica, new_hash: &str) {
    r.registry
        .revoke("c1", Some(new_hash), "credential_rotated");
}

async fn cancelled_within(a: &outbound_world::Attached, within: Duration) -> bool {
    tokio::time::timeout(within, a.token.cancelled())
        .await
        .is_ok()
}

#[tokio::test]
async fn rotate_on_a_severs_the_session_on_b_within_the_poll() {
    let w = world(2, POLL).await;
    let (ra, rb) = (&w.replicas[0], &w.replicas[1]);
    set_credential(&w.pool, H1).await;
    let a = ra.attach_as("c1", Features::default(), H1).await;
    let b = rb.attach_as("c1", Features::default(), H1).await;
    rotate_channel_instance_credential(&w.pool, "c1")
        .await
        .unwrap()
        .unwrap();
    local_revoke(ra, &stored_hash(&w.pool).await);
    assert!(a.token.is_cancelled(), "A's own revoke already ran");
    assert!(
        cancelled_within(&b, 2 * POLL).await,
        "B's session is severed within two polls"
    );
}

#[tokio::test]
async fn delete_on_a_severs_sessions_on_b_and_removes_their_rows() {
    let w = world(2, POLL).await;
    let (ra, rb) = (&w.replicas[0], &w.replicas[1]);
    set_credential(&w.pool, H1).await;
    let a = ra.attach_as("c1", Features::default(), H1).await;
    let b = rb.attach_as("c1", Features::default(), H1).await;
    let rows = [
        ra.presence.uuid_of(a.local).unwrap(),
        rb.presence.uuid_of(b.local).unwrap(),
    ];
    assert!(delete_channel_instance(&w.pool, "c1").await.unwrap());
    ra.registry.revoke("c1", None, "instance_deleted");
    assert!(a.token.is_cancelled());
    assert!(cancelled_within(&b, 2 * POLL).await);
    for row in rows {
        assert!(
            !exists(&w.pool, row).await.unwrap(),
            "the cascade removed the row"
        );
    }
}

#[tokio::test]
async fn a_lost_revoke_notify_is_covered_by_the_poll() {
    let w = world(2, POLL).await;
    let rb = &w.replicas[1];
    set_credential(&w.pool, H1).await;
    let b = rb.attach_as("c1", Features::default(), H1).await;
    rb.bus.drop_notifications(true);
    rotate_channel_instance_credential(&w.pool, "c1")
        .await
        .unwrap()
        .unwrap();
    assert!(
        cancelled_within(&b, 2 * POLL + Duration::from_millis(500)).await,
        "the poll alone severs it"
    );
}

#[tokio::test]
async fn a_session_that_reconnected_with_the_new_credential_is_not_severed() {
    let w = world(1, Duration::from_secs(3600)).await;
    let r = &w.replicas[0];
    set_credential(&w.pool, H1).await;
    let old = r.attach_as("c1", Features::default(), H1).await;
    // The real order: the rotation commits, then the adapter reconnects with the new credential. The loop is stopped so only the
    // explicit passes below run.
    r.watch.halt_for_test().await;
    set_credential(&w.pool, H2).await;
    let new = r.attach_as("c1", Features::default(), H2).await;
    assert_eq!(r.watch.revoke_pass().await, 1);
    assert!(old.token.is_cancelled());
    assert!(!new.token.is_cancelled(), "it already proved the new hash");
    assert_eq!(r.watch.revoke_pass().await, 0, "nothing left to sever");
}

#[tokio::test]
async fn rotate_severs_every_older_session_of_the_instance_on_one_replica() {
    let w = world(2, POLL).await;
    let rb = &w.replicas[1];
    set_credential(&w.pool, H1).await;
    let first = rb.attach_as("c1", Features::default(), H1).await;
    let second = rb.attach_as("c1", Features::default(), H1).await;
    rotate_channel_instance_credential(&w.pool, "c1")
        .await
        .unwrap()
        .unwrap();
    assert!(cancelled_within(&first, 2 * POLL).await);
    assert!(cancelled_within(&second, 2 * POLL).await);
}

// The "attached after the revoke committed" pin is `channel_credential.rs::a_session_that_attaches_after_a_rotation_already_ran_self_revokes`.

// ---------- the re-check of a directly admitted inbound (both coordinator modes) ----------

#[derive(Clone, Copy, Debug)]
enum Mode {
    Single,
    Active,
}

fn scripted() -> FakeLlm {
    FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("reply-0".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]])
}

async fn serve(w: &World, mode: Mode) -> SocketAddr {
    let registry = match mode {
        Mode::Single => Arc::new(ConnectionRegistry::new()),
        Mode::Active => w.replicas[0].registry.clone(),
    };
    let pool = w.pool.clone();
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    let deps = Arc::new(TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        background: Arc::new(kubeclaw_coordinator::task::background::BackgroundJobs::new(
            kubeclaw_coordinator::config::BackgroundConfig::default(),
        )),
        pool: pool.clone(),
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool)),
        llm: Arc::new(scripted()),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: sink.clone(),
        builtins: vec![],
        capabilities: Arc::new(kubeclaw_coordinator::FakeCapability::new(
            vec![],
            HashMap::new(),
        )),
        keyring: None,
        capability_token_ttl: Duration::from_secs(60),
        identity_token_max_bytes:
            kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        model: "test-model".to_string(),
        context_window_tokens: 200_000,
        max_output_tokens: 4096,
        thinking_budget: None,
        large_attachment_max_bytes: 5_242_880,
        pending_attachments: Default::default(),
        default_system_prompt: None,
        live_turns: Default::default(),
        turn_control: Default::default(),
        oidc: None,
        admin_oidc_audience: None,
        reserved_oidc_issuers: Vec::new(),
        matrix: None,
        signed_webhook: None,
        health: kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    });
    let service = ChannelServiceImpl::new(registry, deps, sink);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        Server::builder()
            .add_service(channel_server(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    addr
}

type Tx = mpsc::Sender<ChannelMsg>;
type Rx = tonic::Streaming<CoordinatorMsg>;

async fn connect(addr: SocketAddr) -> (Tx, Rx) {
    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: "c1".to_string(),
            channel_type: "c1-type".to_string(),
            version: "0.0.0".to_string(),
            features: Some(Features::default()),
        })),
    })
    .await
    .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut stream = client.session(req).await.unwrap().into_inner();
    let first = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        first.payload,
        Some(coordinator_msg::Payload::Registered(_))
    ));
    (tx, stream)
}

async fn link_identity(pool: &PgPool, native: &str) {
    let user_id = uuid::Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(user_id)
        .bind(format!("user-{user_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ('channel:c1', $1, $2)")
        .bind(native)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
}

fn inbound(native: &str, key: &str) -> Inbound {
    Inbound {
        conversation_ref: "conv".to_string(),
        native_identity: native.to_string(),
        text: "hi there".to_string(),
        idempotency_key: key.to_string(),
        ..Default::default()
    }
}

/// Sends `i` and returns its terminal End.
async fn run(tx: &Tx, s: &mut Rx, i: Inbound) -> OutboundEnd {
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(i)),
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let m = s.message().await.unwrap().expect("stream ended");
            if let Some(coordinator_msg::Payload::OutboundEnd(end)) = m.payload {
                return end;
            }
        }
    })
    .await
    .expect("no End arrived")
}

async fn consumed(pool: &PgPool) -> (i64, i64, i64) {
    let count = |sql: &'static str| async move {
        sqlx::query_scalar::<_, i64>(sql)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    (
        count("SELECT COUNT(*) FROM turn").await,
        count("SELECT COUNT(*) FROM inbound_seen").await,
        count("SELECT COUNT(*) FROM message").await,
    )
}

/// A session attached with the real credential `cred`, linked user `alice`.
async fn session(mode: Mode) -> (World, Tx, Rx) {
    // The active leg's watch is stopped once the session is attached: the table is then changed without a notify, and no background
    // pass (the attach wake, a resync or a poll) can sever the session before the inbound reaches the admission re-check.
    let w = world(1, Duration::from_secs(3600)).await;
    set_credential(&w.pool, &hash_credential("cred")).await;
    link_identity(&w.pool, "alice").await;
    let addr = serve(&w, mode).await;
    let (tx, mut rx) = connect(addr).await;
    w.replicas[0].watch.halt_for_test().await;
    // `Registered` is sent before the server's own post-attach re-check of the stored hash, which a loaded runner may run late: after the
    // test has already changed the table, so it would sever the session. The read loop starts only once that re-check has passed, so an
    // inbound that is answered proves it has. An identity nobody linked is refused by the identity step without consuming a model reply.
    let probe = run(&tx, &mut rx, inbound("unlinked-probe", "attached")).await;
    assert_ne!(
        probe.error.expect("the unlinked probe is refused").code,
        SESSION_REVOKED_CODE,
        "the session was severed while attaching"
    );
    (w, tx, rx)
}

async fn rotate_without_revoke(pool: &PgPool) {
    set_credential(pool, &hash_credential("rotated-elsewhere")).await;
}

async fn stale_hash_is_refused(mode: Mode) {
    let (w, tx, mut rx) = session(mode).await;
    let before = consumed(&w.pool).await;
    rotate_without_revoke(&w.pool).await;
    let end = run(&tx, &mut rx, inbound("alice", "k1")).await;
    assert_eq!(
        end.error.expect("coded").code,
        SESSION_REVOKED_CODE,
        "{mode:?}"
    );
    assert_eq!(
        consumed(&w.pool).await,
        before,
        "{mode:?}: nothing consumed"
    );
}

#[tokio::test]
async fn a_directly_admitted_inbound_with_a_stale_hash_is_refused() {
    stale_hash_is_refused(Mode::Single).await;
    stale_hash_is_refused(Mode::Active).await;
}

async fn current_hash_is_admitted(mode: Mode) {
    let (_w, tx, mut rx) = session(mode).await;
    let end = run(&tx, &mut rx, inbound("alice", "k1")).await;
    assert!(end.error.is_none(), "{mode:?}: {:?}", end.error);
    assert!(end.text.starts_with("reply-"), "{mode:?}");
}

#[tokio::test]
async fn a_current_hash_inbound_is_admitted() {
    current_hash_is_admitted(Mode::Single).await;
    current_hash_is_admitted(Mode::Active).await;
}

async fn database_error_refuses(mode: Mode) {
    let (w, tx, mut rx) = session(mode).await;
    let before = consumed(&w.pool).await;
    // The re-check's own read fails (the column is gone); everything else the admission reads stays intact, so only a re-check that
    // runs first and fails closed can produce this code.
    sqlx::query("ALTER TABLE channel_instance RENAME COLUMN credential_ref TO credential_ref_gone")
        .execute(&w.pool)
        .await
        .unwrap();
    let end = run(&tx, &mut rx, inbound("alice", "k1")).await;
    assert_eq!(
        end.error.expect("coded").code,
        SESSION_REVOKED_CODE,
        "{mode:?}"
    );
    assert_eq!(
        consumed(&w.pool).await,
        before,
        "{mode:?}: nothing consumed"
    );
}

#[tokio::test]
async fn a_database_error_at_the_recheck_refuses_the_inbound() {
    database_error_refuses(Mode::Single).await;
    database_error_refuses(Mode::Active).await;
}

/// An identity nobody linked is refused by the identity step; with a stale hash the re-check answers first, so it comes before
/// identity, quota and hooks (every later step; the quota and hook steps themselves are not observed).
async fn recheck_comes_first(mode: Mode) {
    let (w, tx, mut rx) = session(mode).await;
    let unlinked = run(&tx, &mut rx, inbound("stranger", "k1")).await;
    let identity_code = unlinked.error.expect("refused").code;
    assert_ne!(
        identity_code, SESSION_REVOKED_CODE,
        "control: the identity step refuses"
    );
    rotate_without_revoke(&w.pool).await;
    let end = run(&tx, &mut rx, inbound("stranger", "k2")).await;
    assert_eq!(
        end.error.expect("coded").code,
        SESSION_REVOKED_CODE,
        "{mode:?}"
    );
}

#[tokio::test]
async fn the_recheck_runs_before_identity_and_every_later_step() {
    recheck_comes_first(Mode::Single).await;
    recheck_comes_first(Mode::Active).await;
}
