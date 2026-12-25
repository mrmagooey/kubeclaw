//! Shared helpers for process-level coordinator tests: the adapter side of a gRPC session, channel/user seeding, polling, and the
//! one-turn row summary. Moved out of `fencing_process.rs` (HA R3, Task 5).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, Ack, ChannelMsg, CoordinatorMsg, Features, Inbound, Register,
};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::Request;
use uuid::Uuid;

/// The deadline of every poll and of the registration handshake.
pub const START: Duration = Duration::from_secs(60);
/// The credential every seeded channel instance accepts.
pub const CRED: &str = "cred";
/// Polls `f` every 100 ms until it returns `Some`; panics naming `what` after [`START`].
pub async fn until<T, F, Fut>(what: &str, mut f: F) -> T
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

/// The adapter side of one gRPC session: the sender, and every frame the coordinator sent on it.
pub struct Adapter {
    pub tx: mpsc::Sender<ChannelMsg>,
    /// The turn id of every `OutboundEnd` the coordinator sent on it.
    pub ends: Arc<Mutex<Vec<String>>>,
    /// The error code of every `OutboundEnd` that carried one.
    pub end_errors: Arc<Mutex<Vec<String>>>,
    /// The error message of every `OutboundEnd` that carried one, in the same order as `end_errors`.
    pub end_error_messages: Arc<Mutex<Vec<String>>>,
    /// Every frame in arrival order as `(kind, turn id)`: kinds `start`, `chunk`, `end`, `presence`, `redact`, `approval_request`,
    /// `approval_resolved`, `tool_activity`, `thinking`, `other`. The turn id is empty for a frame that has none.
    pub frames: Arc<Mutex<Vec<(String, String)>>>,
    /// Set when the coordinator ended the stream (or it failed).
    pub closed: Arc<AtomicBool>,
    reader: tokio::task::JoinHandle<()>,
    /// Ends the request half of the stream (the coordinator then sees the adapter go away).
    hangup: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl Adapter {
    /// The turn ids of the frames of `kind`, in arrival order.
    pub fn frames_of(&self, kind: &str) -> Vec<String> {
        self.frames
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k == kind)
            .map(|(_, t)| t.clone())
            .collect()
    }

    /// Acknowledges the End of `turn` (an `acks` adapter's answer).
    pub async fn ack(&self, turn: &str) {
        self.tx.send(ack_msg(turn)).await.unwrap();
    }

    /// Whether the COORDINATOR ended this session's stream (a revoke, a superseded or pruned session): the reader saw the stream finish or fail.
    /// It stays `false` after the adapter's own [`Self::close`], which aborts the reader before it can record anything; to wait for that
    /// hang-up, poll the `channel_session` rows instead.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// The ADAPTER drops its stream (a restart, a network loss): the reader goes away and the stream with it. The recorded frames stay.
    /// This is not [`Self::is_closed`], which only reports a close by the coordinator and never turns `true` because of this call.
    pub fn close(&self) {
        self.reader.abort();
        if let Some(h) = self.hangup.lock().unwrap().take() {
            let _ = h.send(());
        }
    }
}

fn ack_msg(turn: &str) -> ChannelMsg {
    ChannelMsg {
        payload: Some(channel_msg::Payload::Ack(Ack {
            turn_id: turn.to_string(),
            ..Default::default()
        })),
    }
}

/// The `(kind, turn id)` label of a frame.
fn label(p: &coordinator_msg::Payload) -> (&'static str, String) {
    use coordinator_msg::Payload as P;
    match p {
        P::OutboundStart(f) => ("start", f.turn_id.clone()),
        P::OutboundChunk(f) => ("chunk", f.turn_id.clone()),
        P::OutboundEnd(f) => ("end", f.turn_id.clone()),
        P::Presence(_) => ("presence", String::new()),
        P::Redact(_) => ("redact", String::new()),
        P::ApprovalRequest(f) => (
            "approval_request",
            f.approval
                .as_ref()
                .map(|a| a.id.clone())
                .unwrap_or_default(),
        ),
        P::ApprovalResolved(f) => ("approval_resolved", f.approval_id.clone()),
        P::ToolActivityEvent(_) => ("tool_activity", String::new()),
        P::ThinkingDelta(_) => ("thinking", String::new()),
        P::Registered(_) => ("other", String::new()),
    }
}

/// A plain adapter: no optional feature, acknowledges nothing.
pub async fn connect(grpc: &str, instance: &str) -> Adapter {
    let features = Features {
        max_message_bytes: 65_536,
        ..Default::default()
    };
    connect_with(grpc, instance, features, false).await
}

/// An adapter declaring `features` (`acks`, `approvals`, `streaming`, ...). With `auto_ack` it acknowledges every End at once.
pub async fn connect_with(
    grpc: &str,
    instance: &str,
    mut features: Features,
    auto_ack: bool,
) -> Adapter {
    if features.max_message_bytes == 0 {
        features.max_message_bytes = 65_536;
    }
    let mut client = ChannelServiceClient::connect(format!("http://{grpc}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance.to_string(),
            channel_type: format!("{instance}-type"),
            version: "0.0.0".to_string(),
            features: Some(features),
        })),
    })
    .await
    .unwrap();
    let (hangup, hung_up) = tokio::sync::oneshot::channel::<()>();
    let mut req = Request::new(ReceiverStream::new(rx).take_until(hung_up));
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
    let errors = Arc::new(Mutex::new(Vec::new()));
    let err_sink = errors.clone();
    let messages = Arc::new(Mutex::new(Vec::new()));
    let msg_sink = messages.clone();
    let frames = Arc::new(Mutex::new(Vec::new()));
    let frame_sink = frames.clone();
    let closed = Arc::new(AtomicBool::new(false));
    let closed_flag = closed.clone();
    let ack_tx = tx.clone();
    let reader = tokio::spawn(async move {
        while let Ok(Some(m)) = stream.message().await {
            let Some(payload) = m.payload else { continue };
            let (kind, turn) = label(&payload);
            frame_sink.lock().unwrap().push((kind.to_string(), turn));
            if let coordinator_msg::Payload::OutboundEnd(e) = payload {
                if let Some(err) = e.error {
                    msg_sink.lock().unwrap().push(err.message);
                    err_sink.lock().unwrap().push(err.code);
                }
                sink.lock().unwrap().push(e.turn_id.clone());
                if auto_ack {
                    let _ = ack_tx.send(ack_msg(&e.turn_id)).await;
                }
            }
        }
        closed_flag.store(true, Ordering::SeqCst);
    });
    Adapter {
        tx,
        ends,
        end_errors: errors,
        end_error_messages: messages,
        frames,
        closed,
        reader,
        hangup: Mutex::new(Some(hangup)),
    }
}

pub async fn insert_instance_and_user(pool: &PgPool, id: &str) -> Uuid {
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

pub async fn send_inbound(a: &Adapter, conv: &str, key: &str) {
    send_text(a, conv, key, "hello").await
}

/// [`send_inbound`] with a chosen message text (a chat command such as `/approve CODE`).
pub async fn send_text(a: &Adapter, conv: &str, key: &str, text: &str) {
    a.tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: conv.into(),
            native_identity: "alice-native".into(),
            text: text.into(),
            idempotency_key: key.into(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
}

/// `(state, end_reason, owner_instance, execution, resume_count)` of the one turn row, once it exists.
pub type Facts = (String, Option<String>, Uuid, i32, i32);

pub async fn facts(pool: &PgPool) -> Option<(Uuid, Facts)> {
    sqlx::query_as::<_, (Uuid, String, Option<String>, Uuid, i32, i32)>(
        "SELECT id, state, end_reason, owner_instance, execution, resume_count FROM turn ORDER BY created_at LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .unwrap()
    .map(|(id, s, e, o, x, r)| (id, (s, e, o, x, r)))
}

pub async fn replica_id(pool: &PgPool, port: &str) -> Uuid {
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

/// A schedule that is due now: its conversation, a one-shot schedule with the production invoke grants, then `next_fire_at` moved
/// into the past (HA R4, Task 6). Returns the schedule id.
pub async fn seed_due_schedule(
    pool: &PgPool,
    instance: &str,
    user: Uuid,
    conversation_ref: &str,
    payload: &str,
) -> Uuid {
    kubeclaw_store::conversation::load_or_create_conversation(pool, instance, conversation_ref)
        .await
        .unwrap();
    let principal = kubeclaw_store::PrincipalId(user);
    let id = kubeclaw_store::schedule::create_schedule(
        pool,
        principal,
        instance,
        conversation_ref,
        payload,
        kubeclaw_store::schedule::Trigger::OneShot(chrono::Utc::now()),
    )
    .await
    .unwrap();
    kubeclaw_store::schedule::grant_schedule_invoke(pool, id, principal, instance)
        .await
        .unwrap();
    sqlx::query("UPDATE schedule SET next_fire_at = now() - interval '1 second' WHERE id = $1")
        .bind(id.0)
        .execute(pool)
        .await
        .unwrap();
    id.0
}

/// A `pending` live approval row of `principal` for the conversation [`SEEDED_CHAN`]/[`SEEDED_CONV`], with the channel code hash of
/// `code` (uppercase), as the owner's gate leaves it while it waits, but registered nowhere: no gate waits on it, so only the row, its
/// events and its deciders are under test. `turn` may be a real turn (its `owner_instance` must then be `owner_instance`) or a bare id
/// of no turn row. The digest of its arguments is [`SEEDED_DIGEST`]. Returns the approval id.
pub async fn seed_pending_approval(
    pool: &PgPool,
    turn: Uuid,
    owner_instance: Uuid,
    principal: Uuid,
    code: &str,
) -> Uuid {
    let owner: Option<Uuid> = sqlx::query_scalar("SELECT owner_instance FROM turn WHERE id = $1")
        .bind(turn)
        .fetch_optional(pool)
        .await
        .unwrap();
    if let Some(o) = owner {
        assert_eq!(
            o, owner_instance,
            "the seeded turn belongs to another replica"
        );
    }
    let new = kubeclaw_store::approval_request::NewApproval {
        id: Uuid::new_v4(),
        principal,
        turn_id: turn.to_string(),
        channel_instance: SEEDED_CHAN.into(),
        conversation_ref: SEEDED_CONV.into(),
        tool: "mail__send".into(),
        source: serde_json::json!({"kind": "capability", "capability": "mail"}),
        reasons: serde_json::json!([]),
        rewritten_by: None,
        arguments_sha256: SEEDED_DIGEST.into(),
        rationale: None,
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
        required_resources: None,
        channel_code_hash: Some(kubeclaw_coordinator::turn::approval::code_hash(code)),
        owner_subject: None,
    };
    kubeclaw_store::approval_request::insert(pool, &new)
        .await
        .unwrap();
    new.id
}

/// The channel instance and conversation of [`seed_pending_approval`]'s rows (the process tests' own).
pub const SEEDED_CHAN: &str = "chan-t";
pub const SEEDED_CONV: &str = "conv-1";
/// The arguments digest of a seeded approval.
pub const SEEDED_DIGEST: &str = "abababababababababababababababababababababababababababababababab";

/// A turn-mode delegation token of `turn` at `epoch` (the execution it was minted under), signed with `keyring_json` (the
/// `Coordinator::keyring_json` the replicas share). `via` is the calling capability, as `capability:<name>`.
pub fn mint_turn_token(
    keyring_json: &str,
    sub: Uuid,
    via: &str,
    channel_instance: &str,
    conversation_ref: &str,
    turn: &str,
    epoch: i32,
) -> String {
    use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
    let claims = DelegationClaims {
        cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: None,
        guard_hops: None,
        sub: sub.to_string(),
        via: via.to_string(),
        mode: DelegationMode::Turn,
        turn_id: Some(turn.to_string()),
        channel_instance: Some(channel_instance.to_string()),
        conversation_ref: Some(conversation_ref.to_string()),
        depth: 1,
        epoch: Some(epoch),
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    KeyRing::from_json(keyring_json)
        .unwrap()
        .mint_delegation(&claims, Duration::from_secs(300))
        .unwrap()
}

/// What a gateway call answered.
pub struct GatewayReply {
    pub status: u16,
    pub text: String,
}

impl GatewayReply {
    /// The refusal code: the text before the first colon of the error message (both error shapes), empty when there is none.
    pub fn code(&self) -> String {
        serde_json::from_str::<serde_json::Value>(&self.text)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
            .and_then(|m| m.split(':').next().map(str::to_owned))
            .unwrap_or_default()
    }
}

/// `POST http://{addr}{path}` with the token as `x-api-key` and a JSON body; `extra_headers` are added as given.
pub async fn gateway_post(
    addr: &str,
    path: &str,
    token: &str,
    body: &serde_json::Value,
    extra_headers: &[(&str, &str)],
) -> GatewayReply {
    let mut req = reqwest::Client::new()
        .post(format!("http://{addr}{path}"))
        .header("x-api-key", token)
        .json(body);
    for (k, v) in extra_headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.expect("the gateway answered");
    let status = resp.status().as_u16();
    GatewayReply {
        status,
        text: resp.text().await.unwrap_or_default(),
    }
}

/// A counter or gauge of a replica, `0` while the series has no sample yet.
pub fn count(c: &super::binary::Coordinator, series: &str) -> f64 {
    c.metric(series).unwrap_or(0.0)
}
