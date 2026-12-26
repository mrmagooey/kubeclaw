//! Durable turns, recovery half (docs/specs/2026-11-30-v2-durable-turns.md T5-T9, T13, T16; plan task T3). Real Postgres. A "dead
//! owner" is a random instance id: its rows are seeded through the store with a lapsed lease, and a second process identity (a
//! `TurnDeps` with its own `BackgroundJobs` instance id, its own registry and sink) runs `recover_pass` on the same database.
//! Every wait polls with a deadline. The `serve` shutdown test is in `turn_recovery_serve.rs` (one `serve` per process).

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::control::{Admission, Entered, Owner, SlotKey};
use kubeclaw_coordinator::turn::durable::{inbound_row, running_row, InboundTurnPayload};
use kubeclaw_coordinator::turn::recovery::{
    recover_pass, Recovery, RecoveryCounts, EXPIRED_MESSAGE, INTERRUPTED_MESSAGE, RESTARTED_CODE,
};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{ConnectionRegistry, FakeJobRunner, RegistryOutboundSink};
use kubeclaw_proto::channel::{
    coordinator_msg, CoordinatorMsg, Features, OutboundEnd, OutboundStart,
};
use kubeclaw_proto::prost::Message;
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use kubeclaw_store::conversation::{claim_or_load, Claimed, ConversationId};
use kubeclaw_store::turn::{self as turn_store, EndReason, TurnKind, TurnRow, TurnState};
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

type Rx = mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>>;

const CRED: &str = "cred";

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

fn reply(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]
}

// ---------- fixtures ----------

async fn insert_instance(pool: &PgPool, id: &str) {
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
}

async fn insert_active_user(pool: &PgPool) -> Uuid {
    let user_id = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(user_id)
        .bind(format!("user-{user_id}"))
        .execute(pool)
        .await
        .unwrap();
    user_id
}

async fn conversation_of(
    pool: &PgPool,
    instance: &str,
    conv_ref: &str,
    user: Uuid,
) -> ConversationId {
    match claim_or_load(pool, instance, conv_ref, user, true)
        .await
        .unwrap()
    {
        Claimed::Owned(row) => row.id,
        other => panic!("{other:?}"),
    }
}

/// One process identity: its own registry, sink (with the pool, so acks instances store their Ends), deps and turn control.
struct Proc {
    pool: PgPool,
    deps: Arc<TurnDeps>,
    registry: Arc<ConnectionRegistry>,
    sink: Arc<RegistryOutboundSink>,
    llm: Arc<FakeLlm>,
}

fn process(pool: &PgPool, script: Vec<Vec<StreamEvent>>) -> Proc {
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    sink.set_pool(pool.clone());
    let llm = Arc::new(FakeLlm::scripted(script));
    let deps = Arc::new(TurnDeps {
        outbound: sink.clone(),
        llm: llm.clone(),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        ..common::test_deps(pool.clone())
    });
    Proc {
        pool: pool.clone(),
        deps,
        registry,
        sink,
        llm,
    }
}

impl Proc {
    fn recovery(&self, max_age_secs: u64) -> Recovery {
        Recovery::new(
            self.deps.clone(),
            self.sink.clone(),
            Duration::from_secs(max_age_secs),
        )
    }

    fn id(&self) -> Uuid {
        self.deps.background.instance_id()
    }

    /// A plain (non-acks) session on `instance`, as an adapter that attached.
    fn attach(&self, instance: &str) -> Rx {
        let (tx, rx) = mpsc::channel(64);
        self.registry.attach(
            instance.to_string(),
            Features::default(),
            tx,
            "h".to_string(),
        );
        rx
    }
}

/// Polls `rx` until an End arrives (deadline 15 s), returning it with the Starts seen before it.
async fn next_end(rx: &mut Rx) -> (Vec<OutboundStart>, OutboundEnd) {
    let mut starts = Vec::new();
    let r = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await.expect("session open").unwrap().payload {
                Some(coordinator_msg::Payload::OutboundStart(s)) => starts.push(s),
                Some(coordinator_msg::Payload::OutboundEnd(e)) => return e,
                _ => {}
            }
        }
    })
    .await
    .expect("no End arrived");
    (starts, r)
}

fn payload_for(user: Uuid, text: &str, idem: Option<&str>, hash: &str) -> InboundTurnPayload {
    InboundTurnPayload {
        owner_principal: user,
        owner_anon_subject: None,
        principal: user,
        idem: idem.map(str::to_string),
        text: text.to_string(),
        attachments: vec![],
        weak_sender: None,
        direct: false,
        native_identity: "alice-native".to_string(),
        conversation_kind: 0,
        native_message_id: "native-1".to_string(),
        claim: true,
        verified_hash: hash.to_string(),
    }
}

/// Makes the row look abandoned by a dead owner: another owner, a lease that lapsed, an age of `age_secs`.
async fn abandon(pool: &PgPool, id: Uuid, owner: Uuid, age_secs: i64) {
    sqlx::query(
        "UPDATE turn SET owner_instance = $2, lease_until = now() - interval '10 seconds', \
         created_at = now() - make_interval(secs => $3::float8) WHERE id = $1",
    )
    .bind(id)
    .bind(owner)
    .bind(age_secs as f64)
    .execute(pool)
    .await
    .unwrap();
}

/// A `queued` inbound row (with its dedupe key recorded) of a dead owner.
#[allow(clippy::too_many_arguments)]
async fn seed_queued(
    pool: &PgPool,
    instance: &str,
    conv_ref: &str,
    user: Uuid,
    text: &str,
    idem: Option<&str>,
    hash: &str,
    age_secs: i64,
) -> Uuid {
    let id = Uuid::new_v4();
    let dead = Uuid::new_v4();
    let payload = payload_for(user, text, idem, hash);
    let row = inbound_row(dead, id, instance, conv_ref, user, &payload);
    let mut tx = pool.begin().await.unwrap();
    turn_store::admit_inbound_turn(&mut tx, instance, idem, &row, false)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    abandon(pool, id, dead, age_secs).await;
    id
}

/// A `running` inbound row of a dead owner, with its conversation recorded and its payload gone (the user row exists).
async fn seed_running_inbound(
    pool: &PgPool,
    instance: &str,
    conv_ref: &str,
    user: Uuid,
    conv: ConversationId,
) -> Uuid {
    let id = Uuid::new_v4();
    let dead = Uuid::new_v4();
    let row = inbound_row(
        dead,
        id,
        instance,
        conv_ref,
        user,
        &payload_for(user, "gone", None, "h"),
    );
    let mut tx = pool.begin().await.unwrap();
    turn_store::admit_inbound_turn(&mut tx, instance, None, &row, true)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    turn_store::null_payload(pool, &kubeclaw_store::fence::Fence::fresh(id, dead))
        .await
        .unwrap();
    turn_store::set_conversation_id(pool, &kubeclaw_store::fence::Fence::fresh(id, dead), conv.0)
        .await
        .unwrap();
    abandon(pool, id, dead, 5).await;
    id
}

/// A `running` scheduled or follow-up row of a dead owner.
async fn seed_running(
    pool: &PgPool,
    kind: TurnKind,
    instance: &str,
    conv_ref: &str,
    user: Uuid,
    conv: ConversationId,
    source_ref: String,
) -> Uuid {
    let id = Uuid::new_v4();
    let dead = Uuid::new_v4();
    let row = running_row(dead, kind, id, instance, conv_ref, user, conv.0, source_ref);
    let mut conn = pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &row).await.unwrap();
    drop(conn);
    abandon(pool, id, dead, 5).await;
    id
}

async fn row(pool: &PgPool, id: Uuid) -> TurnRow {
    turn_store::get(pool, id)
        .await
        .unwrap()
        .expect("row exists")
}

async fn until_row(pool: &PgPool, id: Uuid, what: &str, ok: impl Fn(&TurnRow) -> bool) -> TurnRow {
    let mut last = None;
    for _ in 0..500 {
        let r = row(pool, id).await;
        if ok(&r) {
            return r;
        }
        last = Some(r);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("turn row {id} never reached: {what}; last: {last:?}");
}

async fn stored_ends(pool: &PgPool, instance: &str) -> Vec<(String, OutboundEnd)> {
    kubeclaw_store::channel_outbound::pending_for_instance(pool, instance, 50)
        .await
        .unwrap()
        .into_iter()
        .map(|r| {
            (
                r.turn_id,
                OutboundEnd::decode(r.end_frame.as_slice()).unwrap(),
            )
        })
        .collect()
}

fn assert_restarted_end(end: &OutboundEnd, turn: Uuid, message: &str) {
    assert_eq!(end.turn_id, turn.to_string());
    let e = end.error.as_ref().expect("a coded error End");
    assert_eq!(
        (e.code.as_str(), e.message.as_str()),
        (RESTARTED_CODE, message)
    );
}

fn approval(user: Uuid, turn_id: &str, instance: &str, conv_ref: &str) -> NewApproval {
    NewApproval {
        id: Uuid::new_v4(),
        principal: user,
        turn_id: turn_id.to_string(),
        channel_instance: instance.to_string(),
        conversation_ref: conv_ref.to_string(),
        tool: "mail__send".into(),
        source: json!({"kind": "registry"}),
        reasons: json!([{"kind": "approval_tools"}]),
        rewritten_by: None,
        arguments_sha256: "ab".repeat(32),
        rationale: None,
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    }
}

async fn approval_state(pool: &PgPool, id: Uuid) -> (String, Option<String>) {
    let a = ar::get(pool, id).await.unwrap().unwrap();
    (a.state, a.resolution)
}

async fn tool_rows(pool: &PgPool, conv: ConversationId) -> Vec<serde_json::Value> {
    sqlx::query_scalar(
        "SELECT content FROM message WHERE conversation_id = $1 AND role = 'tool' ORDER BY id",
    )
    .bind(conv.0)
    .fetch_all(pool)
    .await
    .unwrap()
}

// ---------- (a) running inbound ----------

/// The shared scenario of (a): a dead owner's running inbound turn with an unanswered `tool_use` in history, a pending approval of that
/// turn (plus a pending approval of ANOTHER turn that must stay untouched).
struct Cut {
    turn: Uuid,
    conv: ConversationId,
    approval: Uuid,
    other_approval: Uuid,
}

async fn seed_cut_turn(pool: &PgPool, instance: &str) -> Cut {
    let user = insert_active_user(pool).await;
    let conv = conversation_of(pool, instance, "conv-a", user).await;
    kubeclaw_store::conversation::append_message(
        pool,
        conv,
        "user",
        &json!([{"type": "text", "text": "send it"}]),
        None,
    )
    .await
    .unwrap();
    kubeclaw_store::conversation::append_message(
        pool,
        conv,
        "assistant",
        &json!([{"type": "tool_use", "id": "tu-1", "name": "mail__send", "input": {}}]),
        None,
    )
    .await
    .unwrap();
    let turn = seed_running_inbound(pool, instance, "conv-a", user, conv).await;
    let mine = approval(user, &turn.to_string(), instance, "conv-a");
    let other = approval(user, "another-turn", instance, "conv-a");
    ar::insert(pool, &mine).await.unwrap();
    ar::insert(pool, &other).await.unwrap();
    Cut {
        turn,
        conv,
        approval: mine.id,
        other_approval: other.id,
    }
}

async fn assert_cut_turn_settled(p: &Proc, cut: &Cut) {
    let r = row(&p.pool, cut.turn).await;
    assert_eq!(
        (r.state, r.end_reason),
        (TurnState::Ended, Some(EndReason::Interrupted)),
        "{r:?}"
    );
    assert!(
        r.end_routed_at.is_some(),
        "the End was handed to the End path: {r:?}"
    );
    let tools = tool_rows(&p.pool, cut.conv).await;
    assert_eq!(
        tools.len(),
        1,
        "one synthetic tool_result heals the orphan: {tools:?}"
    );
    assert_eq!(tools[0][0]["tool_use_id"], "tu-1");
    assert_eq!(tools[0][0]["is_error"], true);
    assert_eq!(
        approval_state(&p.pool, cut.approval).await,
        (
            "cancelled".to_string(),
            Some("coordinator_restart".to_string())
        )
    );
    assert_eq!(
        approval_state(&p.pool, cut.other_approval).await.0,
        "pending",
        "another turn's approval is untouched"
    );
    assert!(
        p.llm.requests().is_empty(),
        "a running turn is never re-run"
    );
}

#[tokio::test]
async fn a_dead_owners_running_turn_is_interrupted_healed_and_its_end_is_stored_for_an_acks_instance(
) {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-acks").await;
    let cut = seed_cut_turn(&pool, "chan-acks").await;
    let p = process(&pool, vec![]);
    p.registry.set_instance_acks("chan-acks", true);

    let counts = recover_pass(&p.recovery(900)).await.unwrap();
    assert_eq!(
        counts,
        RecoveryCounts {
            resumed: 0,
            interrupted: 1,
            expired: 0
        }
    );
    assert_cut_turn_settled(&p, &cut).await;
    let stored = stored_ends(&pool, "chan-acks").await;
    assert_eq!(
        stored.len(),
        1,
        "the End is stored in channel_outbound: {stored:?}"
    );
    assert_eq!(stored[0].0, cut.turn.to_string());
    assert_restarted_end(&stored[0].1, cut.turn, INTERRUPTED_MESSAGE);
    assert_eq!(stored[0].1.conversation_ref, "conv-a");
}

/// `(kind, state)` of every event of approval `id`, oldest first.
async fn approval_events(pool: &PgPool, id: Uuid) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT kind, payload->>'state' FROM approval_event WHERE approval_id = $1 ORDER BY id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_flagged_turn_ended_by_the_recovery_gate_cancels_its_pending_approval_and_writes_the_event(
) {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-flag").await;
    let cut = seed_cut_turn(&pool, "chan-flag").await;
    // An admin cancel flagged the dead owner's running turn: the recovery gate ends it `cancelled`.
    sqlx::query("UPDATE turn SET cancel_requested_at = now() WHERE id = $1")
        .bind(cut.turn)
        .execute(&pool)
        .await
        .unwrap();
    let p = process(&pool, vec![]);
    recover_pass(&p.recovery(900)).await.unwrap();
    let r = row(&pool, cut.turn).await;
    assert_eq!(
        (r.state, r.end_reason),
        (TurnState::Ended, Some(EndReason::Cancelled)),
        "{r:?}"
    );
    assert_eq!(
        approval_state(&pool, cut.approval).await,
        (
            "cancelled".to_string(),
            Some("coordinator_restart".to_string())
        )
    );
    assert_eq!(
        approval_events(&pool, cut.approval).await,
        vec![
            ("created".to_string(), Some("pending".to_string())),
            ("resolved".to_string(), Some("cancelled".to_string()))
        ],
        "the cancel wrote its event"
    );
    assert_eq!(
        approval_state(&pool, cut.other_approval).await.0,
        "pending",
        "another turn's approval is untouched"
    );
    assert_eq!(
        approval_events(&pool, cut.other_approval).await,
        vec![("created".to_string(), Some("pending".to_string()))]
    );
}

#[tokio::test]
async fn a_dead_owners_running_turn_is_interrupted_and_its_end_is_buffered_then_delivered_on_attach_for_a_plain_instance(
) {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-plain").await;
    let cut = seed_cut_turn(&pool, "chan-plain").await;
    let p = process(&pool, vec![]);

    // No adapter has attached yet in this process (startup): the End must be buffered, not refused.
    let counts = recover_pass(&p.recovery(900)).await.unwrap();
    assert_eq!(counts.interrupted, 1);
    assert_cut_turn_settled(&p, &cut).await;
    assert!(
        stored_ends(&pool, "chan-plain").await.is_empty(),
        "a plain instance stores nothing"
    );
    let mut rx = p.attach("chan-plain");
    let (_, end) = next_end(&mut rx).await;
    assert_restarted_end(&end, cut.turn, INTERRUPTED_MESSAGE);
    assert_eq!(end.conversation_ref, "conv-a");

    // A second pass finds nothing: the row is ended.
    assert_eq!(
        recover_pass(&p.recovery(900)).await.unwrap(),
        RecoveryCounts::default()
    );
}

#[tokio::test]
async fn a_plain_instance_with_a_live_session_gets_the_end_at_once() {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-live").await;
    let cut = seed_cut_turn(&pool, "chan-live").await;
    let p = process(&pool, vec![]);
    let mut rx = p.attach("chan-live");
    recover_pass(&p.recovery(900)).await.unwrap();
    let (_, end) = next_end(&mut rx).await;
    assert_restarted_end(&end, cut.turn, INTERRUPTED_MESSAGE);
}

// ---------- (b) (c) queued inbound ----------

#[tokio::test]
async fn a_dead_owners_queued_inbound_row_is_resumed_under_its_original_turn_id_and_completes() {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-q").await;
    let user = insert_active_user(&pool).await;
    let hash = kubeclaw_store::registry::hash_credential(CRED);
    let id = seed_queued(
        &pool,
        "chan-q",
        "conv-q",
        user,
        "please recover this",
        Some("dedupe-1"),
        &hash,
        30,
    )
    .await;
    let p = process(&pool, vec![reply("recovered reply")]);
    let mut rx = p.attach("chan-q");

    let counts = recover_pass(&p.recovery(900)).await.unwrap();
    assert_eq!(
        counts,
        RecoveryCounts {
            resumed: 1,
            interrupted: 0,
            expired: 0
        }
    );
    let (starts, end) = next_end(&mut rx).await;
    assert_eq!(
        end.turn_id,
        id.to_string(),
        "the ORIGINAL turn id carries the End"
    );
    assert!(end.error.is_none(), "{end:?}");
    assert_eq!(end.text, "recovered reply");
    assert!(
        starts
            .iter()
            .all(|s| s.turn_id == id.to_string() && !s.queued),
        "{starts:?}"
    );
    assert!(
        starts.iter().any(|s| s.native_message_id == "native-1"),
        "the Start correlation is restored: {starts:?}"
    );
    let r = until_row(&pool, id, "completed", |r| r.state == TurnState::Ended).await;
    assert_eq!(r.end_reason, Some(EndReason::Completed));
    assert_eq!(r.owner_instance, p.id(), "the row was taken over");
    assert!(r.payload.is_none());
    let requests = p.llm.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        format!("{:?}", requests[0].messages).contains("please recover this"),
        "the model saw the stored text: {:?}",
        requests[0].messages
    );
    assert!(r.conversation_id.is_some());
}

#[tokio::test]
async fn a_queued_row_whose_credential_was_revoked_ends_released_with_the_coded_end_and_frees_its_key(
) {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-rev").await;
    let user = insert_active_user(&pool).await;
    let id = seed_queued(
        &pool,
        "chan-rev",
        "conv-r",
        user,
        "stale",
        Some("dedupe-r"),
        "not-the-current-hash",
        30,
    )
    .await;
    let seen = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM inbound_seen WHERE channel_instance_id = 'chan-rev'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(seen().await, 1, "the key is recorded before recovery");
    let p = process(&pool, vec![reply("must not run")]);
    let mut rx = p.attach("chan-rev");
    let released_before = kubeclaw_coordinator::turn::metrics::recovered_total("released");

    let counts = recover_pass(&p.recovery(900)).await.unwrap();
    assert_eq!(counts.resumed, 1, "it was admitted; the gate refused it");
    let (_, end) = next_end(&mut rx).await;
    assert_eq!(end.turn_id, id.to_string());
    assert_eq!(
        end.error.unwrap().code,
        kubeclaw_coordinator::channel::SESSION_REVOKED_CODE
    );
    let r = until_row(&pool, id, "ended", |r| r.state == TurnState::Ended).await;
    assert_eq!(r.end_reason, Some(EndReason::Released));
    assert_eq!(
        seen().await,
        0,
        "the released key is free for the adapter's replay"
    );
    assert!(
        p.llm.requests().is_empty(),
        "a refused row never reaches the model"
    );
    assert!(
        !p.deps
            .turn_control
            .key_busy(&SlotKey::new("chan-rev", "conv-r")),
        "the slot was released"
    );
    assert!(kubeclaw_coordinator::turn::metrics::recovered_total("released") > released_before);
}

/// Seeds a queued row with a CURRENT credential whose payload fails ONE dequeue gate; asserts the coded End, `released` and a free key.
async fn assert_gate_releases(
    instance: &str,
    code: &str,
    weak_sender: Option<&str>,
    arrange: impl FnOnce(PgPool, Uuid) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>,
) {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, instance).await;
    let user = insert_active_user(&pool).await;
    arrange(pool.clone(), user).await;
    let hash = kubeclaw_store::registry::hash_credential(CRED);
    let id = Uuid::new_v4();
    let dead = Uuid::new_v4();
    let mut payload = payload_for(user, "stale", Some("dedupe-g"), &hash);
    payload.weak_sender = weak_sender.map(str::to_string);
    let row = inbound_row(dead, id, instance, "conv-g", user, &payload);
    let mut tx = pool.begin().await.unwrap();
    turn_store::admit_inbound_turn(&mut tx, instance, Some("dedupe-g"), &row, false)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    abandon(&pool, id, dead, 30).await;
    let p = process(&pool, vec![reply("must not run")]);
    let mut rx = p.attach(instance);

    let counts = recover_pass(&p.recovery(900)).await.unwrap();
    assert_eq!(counts.resumed, 1, "it was admitted; the gate refused it");
    let (_, end) = next_end(&mut rx).await;
    assert_eq!(end.turn_id, id.to_string());
    assert_eq!(end.error.unwrap().code, code);
    let r = until_row(&pool, id, "ended", |r| r.state == TurnState::Ended).await;
    assert_eq!(r.end_reason, Some(EndReason::Released));
    let seen: i64 =
        sqlx::query_scalar("SELECT count(*) FROM inbound_seen WHERE channel_instance_id = $1")
            .bind(instance)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(seen, 0, "the released key is free for the adapter's replay");
    assert!(p.llm.requests().is_empty());
    assert!(
        !p.deps
            .turn_control
            .key_busy(&SlotKey::new(instance, "conv-g")),
        "the slot was released"
    );
}

#[tokio::test]
async fn a_queued_row_whose_sender_needs_a_relink_ends_released_with_the_key_free() {
    assert_gate_releases(
        "chan-relink",
        kubeclaw_coordinator::channel::IDENTITY_NEEDS_RELINK_CODE,
        Some("weak-native"),
        |pool, user| {
            Box::pin(async move {
                sqlx::query("INSERT INTO identity (provider, subject, user_id, needs_relink) VALUES ('channel:chan-relink', 'weak-native', $1, true)")
                    .bind(user)
                    .execute(&pool)
                    .await
                    .unwrap();
            })
        },
    )
    .await;
}

#[tokio::test]
async fn a_queued_row_of_a_group_conversation_no_longer_admitted_ends_released_with_the_key_free() {
    assert_gate_releases(
        "chan-group",
        kubeclaw_coordinator::channel::GROUP_TOOLS_DISABLED_CODE,
        None,
        |pool, _| {
            Box::pin(async move {
                // The payload's conversation kind is unspecified (not Direct): an adapter-attested type with the default `dm_only`
                // policy refuses it.
                sqlx::query("UPDATE channel_manifest SET verification = 'adapter_attested' WHERE type = 'chan-group-type'")
                    .execute(&pool)
                    .await
                    .unwrap();
            })
        },
    )
    .await;
}

// ---------- (d) expired ----------

#[tokio::test]
async fn a_queued_row_older_than_the_max_age_expires_with_the_coded_end_and_keeps_its_key() {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-old").await;
    let user = insert_active_user(&pool).await;
    let hash = kubeclaw_store::registry::hash_credential(CRED);
    let old = seed_queued(
        &pool,
        "chan-old",
        "conv-o",
        user,
        "too old",
        Some("dedupe-o"),
        &hash,
        2000,
    )
    .await;
    let p = process(&pool, vec![reply("must not run")]);
    let mut rx = p.attach("chan-old");

    let counts = recover_pass(&p.recovery(900)).await.unwrap();
    assert_eq!(
        counts,
        RecoveryCounts {
            resumed: 0,
            interrupted: 0,
            expired: 1
        }
    );
    let (_, end) = next_end(&mut rx).await;
    assert_restarted_end(&end, old, EXPIRED_MESSAGE);
    let r = row(&pool, old).await;
    assert_eq!(
        (r.state, r.end_reason),
        (TurnState::Ended, Some(EndReason::Expired))
    );
    assert!(r.end_routed_at.is_some() && r.payload.is_none());
    let seen: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inbound_seen WHERE channel_instance_id = 'chan-old'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        seen, 1,
        "an expired message's key stays recorded: the replay is a duplicate, not a second run"
    );
    assert!(p.llm.requests().is_empty());
}

#[tokio::test]
async fn a_max_age_of_zero_never_resumes_a_queued_row() {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-zero").await;
    let user = insert_active_user(&pool).await;
    let hash = kubeclaw_store::registry::hash_credential(CRED);
    let id = seed_queued(
        &pool,
        "chan-zero",
        "conv-z",
        user,
        "young",
        Some("dedupe-z"),
        &hash,
        1,
    )
    .await;
    let p = process(&pool, vec![reply("must not run")]);
    let counts = recover_pass(&p.recovery(0)).await.unwrap();
    assert_eq!(
        counts,
        RecoveryCounts {
            resumed: 0,
            interrupted: 0,
            expired: 1
        }
    );
    assert_eq!(row(&pool, id).await.end_reason, Some(EndReason::Expired));
    assert!(p.llm.requests().is_empty());
}

// ---------- (e) (f) scheduled and follow-up ----------

async fn schedule_row_pending(
    pool: &PgPool,
    schedule: kubeclaw_store::schedule::ScheduleId,
    turn: Uuid,
) {
    kubeclaw_store::schedule::set_last_turn_id(pool, schedule, &turn.to_string())
        .await
        .unwrap();
    kubeclaw_store::schedule::set_pending_delivery(pool, schedule, true)
        .await
        .unwrap();
}

async fn pending_delivery(pool: &PgPool, schedule: kubeclaw_store::schedule::ScheduleId) -> bool {
    sqlx::query_scalar("SELECT pending_delivery FROM schedule WHERE id = $1")
        .bind(schedule.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_running_scheduled_row_is_interrupted_never_rerun_and_its_pending_delivery_follows_the_end(
) {
    let (pool, _g) = test_pool().await;
    // Plain instance: the End is buffered in memory only, so pending_delivery is cleared at once.
    let (user, plain, sched_plain) = common::due_schedule_fixture(&pool).await;
    let conv_plain = conversation_of(&pool, &plain, common::WATCH_CONV, user.0).await;
    let t_plain = seed_running(
        &pool,
        TurnKind::Scheduled,
        &plain,
        common::WATCH_CONV,
        user.0,
        conv_plain,
        sched_plain.0.to_string(),
    )
    .await;
    schedule_row_pending(&pool, sched_plain, t_plain).await;
    // Acks instance, no session: the End is only stored, so the schedule keeps waiting for the redelivery hook.
    let (user2, acks, sched_acks) = common::due_schedule_fixture(&pool).await;
    let conv_acks = conversation_of(&pool, &acks, common::WATCH_CONV, user2.0).await;
    let t_acks = seed_running(
        &pool,
        TurnKind::Scheduled,
        &acks,
        common::WATCH_CONV,
        user2.0,
        conv_acks,
        sched_acks.0.to_string(),
    )
    .await;
    schedule_row_pending(&pool, sched_acks, t_acks).await;

    let p = process(&pool, vec![reply("must not run")]);
    p.registry.set_instance_acks(&acks, true);
    let counts = recover_pass(&p.recovery(900)).await.unwrap();
    assert_eq!(counts.interrupted, 2);
    for t in [t_plain, t_acks] {
        let r = row(&pool, t).await;
        assert_eq!(
            (r.state, r.end_reason),
            (TurnState::Ended, Some(EndReason::Interrupted)),
            "{r:?}"
        );
        assert!(r.end_routed_at.is_some());
    }
    assert!(
        !pending_delivery(&pool, sched_plain).await,
        "a lost in-memory End must not wedge the schedule"
    );
    assert!(
        pending_delivery(&pool, sched_acks).await,
        "a stored End is redelivered later: the hook clears it then"
    );
    let stored = stored_ends(&pool, &acks).await;
    assert_eq!(stored.len(), 1);
    assert_restarted_end(&stored[0].1, t_acks, INTERRUPTED_MESSAGE);

    // The stored End reaches an attaching acks session and the existing redelivery hook clears pending_delivery (wired in production by
    // `build_wiring`; wired here the same way).
    let hook_pool = pool.clone();
    p.registry
        .set_on_redelivered(Arc::new(move |turn_id: &str| {
            let pool = hook_pool.clone();
            let turn_id = turn_id.to_string();
            tokio::spawn(async move {
                kubeclaw_store::schedule::clear_pending_delivery_by_last_turn_id(&pool, &turn_id)
                    .await
                    .unwrap();
            });
        }));
    kubeclaw_coordinator::channel::outbox::wire(&p.registry, pool.clone());
    let (tx, mut rx) = mpsc::channel(16);
    p.registry.attach(
        acks.clone(),
        Features {
            acks: true,
            ..Default::default()
        },
        tx,
        "h".into(),
    );
    let (_, end) = next_end(&mut rx).await;
    assert_restarted_end(&end, t_acks, INTERRUPTED_MESSAGE);
    for _ in 0..200 {
        if !pending_delivery(&pool, sched_acks).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!pending_delivery(&pool, sched_acks).await);
    assert!(
        p.llm.requests().is_empty(),
        "a scheduled row is never re-run"
    );
}

#[tokio::test]
async fn a_running_follow_up_row_is_interrupted_never_rerun_and_its_task_stays_pending_for_the_delivery_loop(
) {
    use kubeclaw_store::task::{create_task, job_external_id, CreateOutcome, NewTask};
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-f").await;
    let user = insert_active_user(&pool).await;
    let conv = conversation_of(&pool, "chan-f", "conv-f", user).await;
    let task_id = Uuid::new_v4();
    let ext = job_external_id(task_id);
    let created = create_task(
        &pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "job",
            id: Some(task_id),
            global_cap: Some(1000),
            capability: "slow",
            external_id: &ext,
            principal: kubeclaw_store::PrincipalId(user),
            channel_instance: "chan-f",
            conversation_ref: "conv-f",
            conversation_id: conv.0,
            origin_turn_id: "turn-0",
            description: "background tool slow",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(created, CreateOutcome::Created(_)));
    // Completed, result waiting, leased by the follow-up that was cut (the delivery loop leases before it starts the turn).
    sqlx::query(
        "UPDATE task SET status = 'completed', ended_at = now(), result_preview = 'done', result_is_error = false, \
         result_content = '[]'::jsonb, delivery_status = 'pending', next_attempt_at = now() + interval '120 seconds' WHERE id = $1",
    )
    .bind(task_id)
    .execute(&pool)
    .await
    .unwrap();
    let turn = seed_running(
        &pool,
        TurnKind::TaskResult,
        "chan-f",
        "conv-f",
        user,
        conv,
        task_id.to_string(),
    )
    .await;

    let p = process(&pool, vec![reply("must not run")]);
    let mut rx = p.attach("chan-f");
    let counts = recover_pass(&p.recovery(900)).await.unwrap();
    assert_eq!(counts.interrupted, 1);
    let r = row(&pool, turn).await;
    assert_eq!(
        (r.state, r.end_reason),
        (TurnState::Ended, Some(EndReason::Interrupted))
    );
    let (_, end) = next_end(&mut rx).await;
    assert_restarted_end(&end, turn, INTERRUPTED_MESSAGE);
    let (status, leased): (String, bool) =
        sqlx::query_as("SELECT delivery_status, next_attempt_at > now() FROM task WHERE id = $1")
            .bind(task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        status, "pending",
        "recovery leaves the task to the delivery loop"
    );
    assert!(
        leased,
        "it is redelivered as a NEW turn once its lease expires"
    );
    assert!(
        p.llm.requests().is_empty(),
        "a follow-up row is never re-run"
    );

    // The delivery lease lapses: the delivery loop runs a NEW follow-up turn (a different turn id) and the task is delivered.
    sqlx::query("UPDATE task SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(task_id)
        .execute(&pool)
        .await
        .unwrap();
    // Delivery re-authorizes the task's resource under the channel's ceiling: a verified channel type with the grants in place.
    sqlx::query("UPDATE channel_manifest SET verification = 'oidc_jwt' WHERE type = 'chan-f-type'")
        .execute(&pool)
        .await
        .unwrap();
    common::grant_both(
        &pool,
        &kubeclaw_store::PrincipalId(user),
        "chan-f",
        "tool:slow",
    )
    .await;
    let outcomes =
        kubeclaw_coordinator::task::delivery::deliver_pending_and_wait(&p.deps, chrono::Utc::now())
            .await
            .unwrap();
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    let (_, end2) = next_end(&mut rx).await;
    assert_ne!(
        end2.turn_id,
        turn.to_string(),
        "a NEW turn, not the cut one"
    );
    assert!(end2.error.is_none(), "{end2:?}");
    assert_eq!(p.llm.requests().len(), 1, "the follow-up ran once");
    let delivered: String = sqlx::query_scalar("SELECT delivery_status FROM task WHERE id = $1")
        .bind(task_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(delivered, "delivered");
}

// ---------- heal under the slot, poison rows ----------

#[tokio::test]
async fn a_live_turn_holding_the_slot_skips_the_eager_heal_and_a_free_slot_is_left_free_after_it() {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-heal").await;
    let cut = seed_cut_turn(&pool, "chan-heal").await;
    let p = process(&pool, vec![]);
    let live = p
        .deps
        .turn_control
        .try_start(
            SlotKey::new("chan-heal", "conv-a"),
            Admission {
                turn_id: "live-turn".to_string(),
                owner: Owner::new(kubeclaw_store::PrincipalId(Uuid::new_v4()), ""),
                idempotency_key: None,
            },
        )
        .expect("the slot is free");

    let counts = recover_pass(&p.recovery(900)).await.unwrap();
    assert_eq!(counts.interrupted, 1);
    let r = row(&pool, cut.turn).await;
    assert_eq!(
        r.end_reason,
        Some(EndReason::Interrupted),
        "the row is settled regardless"
    );
    assert!(
        tool_rows(&pool, cut.conv).await.is_empty(),
        "the live turn's in-flight tool_use got no synthetic result"
    );
    drop(live);

    // A second dead row on the same conversation, slot now free: it heals, and the slot is released afterwards.
    let again = seed_running_inbound(
        &pool,
        "chan-heal",
        "conv-a",
        insert_active_user(&pool).await,
        cut.conv,
    )
    .await;
    recover_pass(&p.recovery(900)).await.unwrap();
    assert_eq!(
        row(&pool, again).await.end_reason,
        Some(EndReason::Interrupted)
    );
    assert_eq!(
        tool_rows(&pool, cut.conv).await.len(),
        1,
        "a free slot heals"
    );
    assert!(
        p.deps
            .turn_control
            .try_start(
                SlotKey::new("chan-heal", "conv-a"),
                Admission {
                    turn_id: "after".to_string(),
                    owner: Owner::new(kubeclaw_store::PrincipalId(Uuid::new_v4()), ""),
                    idempotency_key: None,
                },
            )
            .is_some(),
        "the heal released the slot"
    );
}

#[tokio::test]
async fn a_row_whose_settling_fails_does_not_block_the_rows_behind_it() {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-poison").await;
    let user = insert_active_user(&pool).await;
    let conv = conversation_of(&pool, "chan-poison", "conv-p", user).await;
    let poison = seed_running_inbound(&pool, "chan-poison", "conv-p", user, conv).await;
    let good = seed_running_inbound(&pool, "chan-poison", "conv-q", user, conv).await;
    sqlx::query("UPDATE turn SET created_at = now() - interval '1 hour' WHERE id = $1")
        .bind(poison)
        .execute(&pool)
        .await
        .unwrap();
    // Ending this one row always fails (a CHECK on the ended shape), so its savepoint rolls back.
    sqlx::query(&format!(
        "ALTER TABLE turn ADD CONSTRAINT test_poison CHECK (id <> '{poison}' OR state <> 'ended') NOT VALID"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let p = process(&pool, vec![]);

    for _ in 0..2 {
        let counts = recover_pass(&p.recovery(900)).await.unwrap();
        assert!(counts.interrupted <= 1, "{counts:?}");
        assert_eq!(
            row(&pool, good).await.end_reason,
            Some(EndReason::Interrupted),
            "the row behind the poison one is settled"
        );
        let r = row(&pool, poison).await;
        assert_eq!(
            r.state,
            TurnState::Running,
            "the poison row is left for the next pass: {r:?}"
        );
        assert_ne!(r.owner_instance, p.id(), "and was not taken over");
    }
}

// ---------- (g) own rows ----------

#[tokio::test]
async fn a_row_of_this_process_with_a_lapsed_lease_is_not_claimed_but_a_dead_owners_is() {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-own").await;
    let user = insert_active_user(&pool).await;
    let conv = conversation_of(&pool, "chan-own", "conv-own", user).await;
    let p = process(&pool, vec![]);
    let own = seed_running_inbound(&pool, "chan-own", "conv-own", user, conv).await;
    abandon(&pool, own, p.id(), 5).await;
    let dead = seed_running_inbound(&pool, "chan-own", "conv-dead", user, conv).await;

    let counts = recover_pass(&p.recovery(900)).await.unwrap();
    assert_eq!(counts.interrupted, 1);
    let r = row(&pool, own).await;
    assert_eq!(
        r.state,
        TurnState::Running,
        "a live process never reclaims its own rows: {r:?}"
    );
    assert_eq!(
        row(&pool, dead).await.end_reason,
        Some(EndReason::Interrupted)
    );
    // A second pass still leaves it alone.
    assert_eq!(
        recover_pass(&p.recovery(900)).await.unwrap(),
        RecoveryCounts::default()
    );
    assert_eq!(row(&pool, own).await.state, TurnState::Running);
}

// ---------- (h) enter_recovered ----------

#[tokio::test]
async fn recovery_admits_in_created_at_order_ignores_the_owner_cap_and_expires_rows_beyond_the_key_cap(
) {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-cap").await;
    let user = insert_active_user(&pool).await;
    let hash = kubeclaw_store::registry::hash_credential(CRED);
    let p = process(&pool, vec![]);
    // A live turn of this process holds the key's slot, so every recovered row queues behind it.
    let key = SlotKey::new("chan-cap", "conv-cap");
    let held = match p.deps.turn_control.enter(
        key.clone(),
        Admission {
            turn_id: Uuid::new_v4().to_string(),
            owner: Owner::new(kubeclaw_store::PrincipalId(user), "alice-native"),
            idempotency_key: None,
        },
    ) {
        Entered::Running(g) => g,
        other => panic!("{other:?}"),
    };
    // 10 rows of ONE owner, oldest first (ages 100, 90, ... 10 s).
    let mut ids = Vec::new();
    for i in 0..10 {
        ids.push(
            seed_queued(
                &pool,
                "chan-cap",
                "conv-cap",
                user,
                &format!("m{i}"),
                Some(&format!("k{i}")),
                &hash,
                100 - 10 * i,
            )
            .await,
        );
    }
    let counts = recover_pass(&p.recovery(900)).await.unwrap();
    assert_eq!(
        counts,
        RecoveryCounts {
            resumed: 8,
            interrupted: 0,
            expired: 2
        },
        "8 fit the key's queue although the owner cap is 4; the rest expire"
    );
    let queued: Vec<String> = p
        .deps
        .turn_control
        .snapshot()
        .into_iter()
        .filter(|t| t.state == kubeclaw_coordinator::turn::control::TurnState::Queued)
        .map(|t| t.turn_id)
        .collect();
    assert_eq!(
        queued,
        ids[..8].iter().map(|i| i.to_string()).collect::<Vec<_>>(),
        "admitted in created_at order (the per-key FIFO)"
    );
    for id in &ids[8..] {
        let r = row(&pool, *id).await;
        assert_eq!(r.end_reason, Some(EndReason::Expired), "{r:?}");
    }
    for id in &ids[..8] {
        let r = row(&pool, *id).await;
        assert_eq!(
            (r.state, r.owner_instance),
            (TurnState::Queued, p.id()),
            "taken over, still waiting: {r:?}"
        );
    }
    drop(held);
}

// ---------- (j) metrics ----------

#[tokio::test]
async fn the_recovery_counters_and_the_unfinished_gauge_are_exposed() {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-m").await;
    seed_cut_turn(&pool, "chan-m").await;
    let before = kubeclaw_coordinator::turn::metrics::recovered_total("interrupted");
    let p = process(&pool, vec![]);
    recover_pass(&p.recovery(900)).await.unwrap();
    assert!(kubeclaw_coordinator::turn::metrics::recovered_total("interrupted") > before);
    let failed = kubeclaw_coordinator::outbox_metrics::sample_once(&pool).await;
    assert!(failed.is_empty(), "{failed:?}");
    let text = kubeclaw_coordinator::metrics::render_all();
    assert!(
        text.contains("# TYPE kubeclaw_turns_recovered_total counter\n"),
        "{text}"
    );
    assert!(
        text.contains("# TYPE kubeclaw_turn_rows_unfinished gauge\n"),
        "{text}"
    );
    for o in ["resumed", "interrupted", "expired", "released"] {
        assert!(
            text.contains(&format!(
                "kubeclaw_turns_recovered_total{{outcome=\"{o}\"}} "
            )),
            "{o}: {text}"
        );
    }
    // The gauge is process-global and other tests in this binary sample too: only its presence and shape are asserted.
    assert!(
        text.lines()
            .any(|l| l.starts_with("kubeclaw_turn_rows_unfinished ")),
        "{text}"
    );
}

/// R8 single-mode change 4: nothing reads a stale `pending` row closed any more (`row_view` never writes); the periodic recovery pass
/// closes it through `cancel_pending_for_dead_owners`' stale clause, with no dead owner at all.
#[tokio::test]
async fn the_recovery_pass_closes_a_pending_row_stale_past_its_expiry_and_leaves_a_fresh_one() {
    let (pool, _g) = test_pool().await;
    insert_instance(&pool, "chan-stale").await;
    let user = insert_active_user(&pool).await;
    let mut stale = approval(user, "no-turn-1", "chan-stale", "conv-s");
    stale.expires_at = chrono::Utc::now() - chrono::Duration::seconds(31);
    let mut fresh = approval(user, "no-turn-2", "chan-stale", "conv-s");
    fresh.expires_at = chrono::Utc::now() - chrono::Duration::seconds(5);
    ar::insert(&pool, &stale).await.unwrap();
    ar::insert(&pool, &fresh).await.unwrap();
    let p = process(&pool, vec![]);
    recover_pass(&p.recovery(900)).await.unwrap();
    assert_eq!(
        approval_state(&pool, stale.id).await,
        (
            "cancelled".to_string(),
            Some("coordinator_restart".to_string())
        )
    );
    assert_eq!(
        approval_state(&pool, fresh.id).await.0,
        "pending",
        "within the stale window the owner's own expiry still decides"
    );
}
