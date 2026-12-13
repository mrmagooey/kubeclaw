//! Conversation slots across REAL `kubeclaw-coordinator` binaries on one database (HA R7, Task 8): two replicas admitting one
//! conversation, queue order across replicas, an admin cancel and a conversation delete through the replica that does not own the
//! turn, a killed or frozen admitter, a drained admitter and a killed maintenance holder. The model is the stub Anthropic server
//! whose FIRST request is held until released; every later request is answered at once. Every wait polls a row or a metric with a
//! deadline; the "never two running" check is a sampled read of the row count next to the unique index that enforces it.

mod common;

use std::time::Duration;

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use chrono::{DateTime, Utc};
use common::binary::Coordinator;
use common::llm_stub::LlmStub;
use common::process::{
    connect, insert_instance_and_user, replica_id, seed_due_schedule, send_inbound, until, Adapter,
    CRED, START,
};
use common::{grant_role, http_login};
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::history::INSTANCE_HEADER;
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::DeleteConversationRequest;
use kubeclaw_store::turn::{self as turn_store, NewTurn, TurnKind};
use kubeclaw_store::ANONYMOUS_PRINCIPAL;
use sqlx::PgPool;
use tonic::metadata::MetadataValue;
use tonic::Request;
use uuid::Uuid;

const CHAN: &str = "chan-t";
const CONV: &str = "conv-1";
const ADMIN: &str = "admin";
const PASSWORD: &str = "admin password 123";
const COMPLETED: &str = "kubeclaw_turns_total{kind=\"inbound\",outcome=\"completed\"}";
const FENCED: &str = "kubeclaw_turns_total{kind=\"inbound\",outcome=\"fenced\"}";
const CANCEL_POLL_OK: &str = "kubeclaw_loop_passes_total{loop=\"turn_cancel_poll\",result=\"ok\"}";

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn active(url: &str, stub: &LlmStub) -> Coordinator {
    Coordinator::launch_active_with(
        url,
        &[
            ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", &stub.base_url()),
            ("KUBECLAW_COORDINATOR_SIGNAL_POLL_MS", "500"),
            ("KUBECLAW_COORDINATOR_LEADER_POLL_MS", "500"),
            ("KUBECLAW_UNSTABLE_RECOVERY_TICK_MS", "500"),
        ],
    )
}

/// Two ready replicas on one database, an admin, one channel instance with one adapter session per replica.
struct Rig {
    pool: PgPool,
    stub: LlmStub,
    a: Coordinator,
    b: Coordinator,
    a_id: Uuid,
    b_id: Uuid,
    user: Uuid,
    admin: Uuid,
    adapter_a: Adapter,
    adapter_b: Adapter,
    _g: kubeclaw_test_support::Guard,
}

impl Rig {
    fn logs(&self) -> String {
        format!("A:\n{}\nB:\n{}", self.a.log(), self.b.log())
    }

    /// Fails with both logs unless `ok`.
    fn check(&self, ok: bool, what: &str) {
        assert!(ok, "{what}\n{}", self.logs());
    }
}

async fn seed_admin(pool: &PgPool) -> Uuid {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(PASSWORD.as_bytes(), &salt)
        .unwrap()
        .to_string();
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(ADMIN)
    .bind(&hash)
    .fetch_one(pool)
    .await
    .unwrap();
    grant_role(pool, "user", &id.to_string(), "admin", "admin:turns").await;
    id
}

async fn rig() -> Rig {
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let admin = seed_admin(&pool).await;
    let user = insert_instance_and_user(&pool, CHAN).await;
    let stub = LlmStub::start().await;
    let (mut a, mut b) = (active(&url, &stub), active(&url, &stub));
    a.wait_ready(START);
    b.wait_ready(START);
    let (a_id, b_id) = (
        replica_id(&pool, &a.grpc).await,
        replica_id(&pool, &b.grpc).await,
    );
    for id in [a_id, b_id] {
        until("the replica is ready", || async {
            sqlx::query_scalar::<_, bool>(
                "SELECT ready_since IS NOT NULL FROM coordinator_instance WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .then_some(())
        })
        .await;
    }
    let (adapter_a, adapter_b) = (connect(&a.grpc, CHAN).await, connect(&b.grpc, CHAN).await);
    Rig {
        pool,
        stub,
        a,
        b,
        a_id,
        b_id,
        user,
        admin,
        adapter_a,
        adapter_b,
        _g: g,
    }
}

/// One row of the conversation's slot state.
#[derive(Debug, Clone)]
struct SlotRow {
    id: Uuid,
    kind: String,
    state: String,
    end_reason: Option<String>,
    owner: Uuid,
    admitted_by: Option<Uuid>,
    execution: i32,
    started_at: Option<DateTime<Utc>>,
    ended_at: Option<DateTime<Utc>>,
}

/// Every turn row of `conv`, in `queue_seq` order.
async fn slot_rows(pool: &PgPool, conv: &str) -> Vec<SlotRow> {
    sqlx::query_as::<_, (Uuid, String, String, Option<String>, Uuid, Option<Uuid>, i32, Option<DateTime<Utc>>, Option<DateTime<Utc>>)>(
        "SELECT id, kind, state, end_reason, owner_instance, admitted_by, execution, started_at, ended_at \
         FROM turn WHERE channel_instance_id = $1 AND conversation_ref = $2 ORDER BY queue_seq",
    )
    .bind(CHAN)
    .bind(conv)
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .map(|(id, kind, state, end_reason, owner, admitted_by, execution, started_at, ended_at)| SlotRow {
        id, kind, state, end_reason, owner, admitted_by, execution, started_at, ended_at,
    })
    .collect()
}

/// The `queue_seq` order of the conversation's turn ids.
async fn queue_order(pool: &PgPool, conv: &str) -> Vec<Uuid> {
    slot_rows(pool, conv)
        .await
        .into_iter()
        .map(|r| r.id)
        .collect()
}

async fn running_count(pool: &PgPool, conv: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM turn WHERE channel_instance_id = $1 AND conversation_ref = $2 AND state = 'running'",
    )
    .bind(CHAN)
    .bind(conv)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `samples` reads of the running count (a few ms apart, so they span several scheduler turns); returns the highest seen.
async fn running_never_exceeds_one(pool: &PgPool, conv: &str, samples: usize) -> i64 {
    let mut max = 0;
    for _ in 0..samples {
        max = max.max(running_count(pool, conv).await);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    max
}

/// Waits until `n` rows of `conv` exist; returns them.
async fn wait_rows(pool: &PgPool, conv: &str, n: usize) -> Vec<SlotRow> {
    until(&format!("{n} turn rows of {conv}"), || async {
        let rows = slot_rows(pool, conv).await;
        (rows.len() == n).then_some(rows)
    })
    .await
}

/// Sends one inbound through `via` and waits for its row to appear (the `total`-th of the conversation); returns its id.
async fn say(r: &Rig, via: &Adapter, conv: &str, key: &str, total: usize) -> Uuid {
    send_inbound(via, conv, key).await;
    let rows = wait_rows(&r.pool, conv, total).await;
    rows.last().unwrap().id
}

/// Waits until `n` rows of `conv` have ended, sampling the running count at every poll; returns the highest count seen. Panics with
/// both logs when more than one row ever ran at once.
async fn wait_ended(r: &Rig, conv: &str, n: usize) -> i64 {
    let max = std::sync::atomic::AtomicI64::new(0);
    until(&format!("{n} ended rows of {conv}"), || async {
        max.fetch_max(
            running_count(&r.pool, conv).await,
            std::sync::atomic::Ordering::SeqCst,
        );
        let rows = slot_rows(&r.pool, conv).await;
        (rows.iter().filter(|x| x.state == "ended").count() == n).then_some(())
    })
    .await;
    let max = max.load(std::sync::atomic::Ordering::SeqCst);
    r.check(max <= 1, &format!("{max} rows ran at once"));
    max
}

fn ends_of(a: &Adapter) -> Vec<String> {
    a.ends.lock().unwrap().clone()
}

/// Waits until `a`'s session saw `n` End frames.
async fn wait_ends(a: &Adapter, n: usize) {
    until(&format!("{n} End frames"), || async {
        (ends_of(a).len() >= n).then_some(())
    })
    .await;
}

fn ids(v: &[Uuid]) -> Vec<String> {
    v.iter().map(|i| i.to_string()).collect()
}

/// Runs the rows in `order` to completion and asserts: all `completed`, started strictly in order (each `started_at` after the
/// previous `ended_at`), never two running.
fn assert_serial_completion(rows: &[SlotRow], order: &[Uuid], ctx: &str) {
    let by_id = |id: &Uuid| rows.iter().find(|r| r.id == *id).expect("row exists");
    for id in order {
        let r = by_id(id);
        assert_eq!(
            (r.state.as_str(), r.end_reason.as_deref()),
            ("ended", Some("completed")),
            "{id}\n{ctx}"
        );
    }
    for w in order.windows(2) {
        let (first, second) = (by_id(&w[0]), by_id(&w[1]));
        assert!(
            second.started_at.unwrap() >= first.ended_at.unwrap(),
            "{:?} started before {:?} ended\n{ctx}",
            second,
            first
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_inbounds_on_two_replicas_for_one_conversation_serialise() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    let first = say(&r, &r.adapter_a, CONV, "k-1", 1).await;
    r.stub.wait_calls(1).await;
    let second = say(&r, &r.adapter_b, CONV, "k-2", 2).await;
    let rows = slot_rows(&r.pool, CONV).await;
    let ctx = r.logs();
    assert_eq!(
        rows.iter().map(|x| x.id).collect::<Vec<_>>(),
        vec![first, second],
        "{ctx}"
    );
    assert_eq!(
        (rows[0].state.as_str(), rows[0].owner),
        ("running", r.a_id),
        "{ctx}"
    );
    assert_eq!(
        (rows[1].state.as_str(), rows[1].admitted_by),
        ("queued", Some(r.b_id)),
        "{ctx}"
    );
    // 50 reads while the held turn runs and the other waits: one running row, always.
    assert_eq!(
        running_never_exceeds_one(&r.pool, CONV, 50).await,
        1,
        "{ctx}"
    );
    assert_eq!(
        r.stub.calls(),
        1,
        "the queued turn must not call the model\n{ctx}"
    );

    r.stub.release_first();
    wait_ended(&r, CONV, 2).await;
    let rows = slot_rows(&r.pool, CONV).await;
    assert_serial_completion(&rows, &[first, second], &r.logs());
    // Each End went to the session of the replica that admitted the turn.
    wait_ends(&r.adapter_a, 1).await;
    wait_ends(&r.adapter_b, 1).await;
    assert_eq!(ends_of(&r.adapter_a), ids(&[first]), "{}", r.logs());
    assert_eq!(ends_of(&r.adapter_b), ids(&[second]), "{}", r.logs());
    assert_eq!(r.stub.calls(), 2, "{}", r.logs());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_order_is_the_same_whichever_replica_admitted() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    let head = say(&r, &r.adapter_a, CONV, "k-0", 1).await;
    r.stub.wait_calls(1).await;
    // A, B, A, B behind the held turn; each is waited for so the send order IS the queue order.
    let mut sent = vec![head];
    for (i, via) in [&r.adapter_a, &r.adapter_b, &r.adapter_a, &r.adapter_b]
        .into_iter()
        .enumerate()
    {
        sent.push(say(&r, via, CONV, &format!("k-{}", i + 1), i + 2).await);
    }
    let rows = slot_rows(&r.pool, CONV).await;
    assert_eq!(
        rows.iter().map(|x| x.id).collect::<Vec<_>>(),
        sent,
        "{}",
        r.logs()
    );
    let admitters: Vec<Option<Uuid>> = rows[1..].iter().map(|x| x.admitted_by).collect();
    assert_eq!(
        admitters,
        vec![Some(r.a_id), Some(r.b_id), Some(r.a_id), Some(r.b_id)],
        "{}",
        r.logs()
    );
    assert_eq!(running_never_exceeds_one(&r.pool, CONV, 50).await, 1);

    r.stub.release_first();
    wait_ended(&r, CONV, 5).await;
    let rows = slot_rows(&r.pool, CONV).await;
    assert_serial_completion(&rows, &sent, &r.logs());
    // Completion order is `queue_seq` order.
    let mut by_end: Vec<&SlotRow> = rows.iter().collect();
    by_end.sort_by_key(|x| x.ended_at);
    assert_eq!(
        by_end.iter().map(|x| x.id).collect::<Vec<_>>(),
        sent,
        "{}",
        r.logs()
    );
    until("every End frame arrived", || async {
        ((ends_of(&r.adapter_a).len() + ends_of(&r.adapter_b).len()) == 5).then_some(())
    })
    .await;
    let mut all = ends_of(&r.adapter_a);
    all.extend(ends_of(&r.adapter_b));
    all.sort();
    let mut want = ids(&sent);
    want.sort();
    assert_eq!(all, want, "one End per turn\n{}", r.logs());
}

/// A holds a running turn and two queued rows (all admitted through A); returns `(running, queued1, queued2)`.
async fn a_with_two_queued(r: &Rig) -> (Uuid, Uuid, Uuid) {
    let head = say(r, &r.adapter_a, CONV, "k-0", 1).await;
    r.stub.wait_calls(1).await;
    let q1 = say(r, &r.adapter_a, CONV, "k-1", 2).await;
    let q2 = say(r, &r.adapter_a, CONV, "k-2", 3).await;
    let rows = slot_rows(&r.pool, CONV).await;
    for (row, state) in rows.iter().zip(["running", "queued", "queued"]) {
        r.check(
            row.state == state && row.owner == r.a_id,
            &format!("{row:?} should be {state} on A"),
        );
    }
    (head, q1, q2)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_turn_survives_its_admitters_kill9_and_runs_on_the_peer_in_order() {
    let _s = SERIAL.lock().await;
    let mut r = rig().await;
    let (head, q1, q2) = a_with_two_queued(&r).await;
    let order = queue_order(&r.pool, CONV).await;
    assert_eq!(order, vec![head, q1, q2]);

    r.a.kill9();
    wait_ended(&r, CONV, 3).await;
    let rows = slot_rows(&r.pool, CONV).await;
    let ctx = r.logs();
    // The same ids, each once, all on B, in queue order; the running one was resumed (execution 1), the queued ones claimed (>= 1).
    assert_eq!(
        rows.iter().map(|x| x.id).collect::<Vec<_>>(),
        order,
        "{ctx}"
    );
    assert_serial_completion(&rows, &order, &ctx);
    for row in &rows {
        assert_eq!(row.owner, r.b_id, "{row:?}\n{ctx}");
        assert!(row.execution >= 1, "{row:?}\n{ctx}");
    }
    wait_ends(&r.adapter_b, 3).await;
    assert_eq!(ends_of(&r.adapter_b), ids(&order), "{}", r.logs());
    assert!(r.adapter_b.end_errors.lock().unwrap().is_empty(), "{ctx}");
    // A's held call plus one call per turn on B.
    assert_eq!(r.stub.calls(), 4, "{ctx}");
    assert_eq!(r.b.metric(COMPLETED), Some(3.0), "{ctx}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_frozen_admitters_queued_head_is_claimed_and_the_thawed_admitter_runs_nothing() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    let (head, q1, q2) = a_with_two_queued(&r).await;
    let order = vec![head, q1, q2];

    // A is frozen past its heartbeat window (15 s): B takes the running turn and claims both queued rows.
    r.a.sigstop();
    wait_ended(&r, CONV, 3).await;
    let rows = slot_rows(&r.pool, CONV).await;
    assert_serial_completion(&rows, &order, &r.logs());
    for row in &rows {
        assert_eq!(row.owner, r.b_id, "{row:?}\n{}", r.logs());
    }
    assert_eq!(r.stub.calls(), 4, "{}", r.logs());

    // Thaw A with its held model call released: its execution of the head is fenced, its waiters' promotes are fenced.
    r.stub.release_first();
    r.a.sigcont();
    until("A counts its execution as fenced", || async {
        (r.a.metric(FENCED).unwrap_or(0.0) >= 1.0).then_some(())
    })
    .await;
    let base = r.a.metric(CANCEL_POLL_OK).unwrap_or(0.0);
    until("A runs four more passes after the thaw", || async {
        (r.a.metric(CANCEL_POLL_OK).unwrap_or(0.0) >= base + 4.0).then_some(())
    })
    .await;
    let ctx = r.logs();
    let rows = slot_rows(&r.pool, CONV).await;
    assert_serial_completion(&rows, &order, &ctx);
    assert_eq!(rows.len(), 3, "{ctx}");
    for row in &rows {
        assert_eq!(row.owner, r.b_id, "{row:?}\n{ctx}");
    }
    // One model call per turn on B and A's held one: the thawed A started nothing.
    assert_eq!(r.stub.calls(), 4, "{ctx}");
    assert_eq!(r.a.metric(COMPLETED).unwrap_or(0.0), 0.0, "{ctx}");
    assert_eq!(r.b.metric(COMPLETED), Some(3.0), "{ctx}");
    // No duplicate End: B sent one per turn, A none.
    wait_ends(&r.adapter_b, 3).await;
    assert_eq!(ends_of(&r.adapter_b), ids(&order), "{ctx}");
    assert!(ends_of(&r.adapter_a).is_empty(), "{ctx}");
    assert_eq!(running_count(&r.pool, CONV).await, 0, "{ctx}");
}

async fn audit_rows(pool: &PgPool, turn: Uuid, admin: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM authz_audit WHERE resource = $1 AND verb = 'admin' AND principal = $2",
    )
    .bind(format!("turn:{turn}"))
    .bind(admin)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn cancel_via(r: &Rig, via: &Coordinator, turn: Uuid) -> u16 {
    let token = http_login(via.admin.parse().unwrap(), ADMIN, PASSWORD).await;
    reqwest::Client::new()
        .post(format!("http://{}/admin/turns/{turn}/cancel", via.admin))
        .bearer_auth(token)
        .send()
        .await
        .unwrap_or_else(|e| panic!("{e}\n{}", r.logs()))
        .status()
        .as_u16()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_flag_survives_the_owners_kill9_and_the_resumed_turn_ends_cancelled() {
    let _s = SERIAL.lock().await;
    let mut r = rig().await;
    let turn = say(&r, &r.adapter_a, CONV, "k-1", 1).await;
    r.stub.wait_calls(1).await;
    // A is frozen first, so it cannot act on the flag before it dies (no timing involved).
    r.a.sigstop();
    assert_eq!(cancel_via(&r, &r.b, turn).await, 202, "{}", r.logs());
    r.a.kill9();
    until("B ends the flagged turn cancelled", || async {
        let rows = slot_rows(&r.pool, CONV).await;
        let row = rows.first()?;
        (row.state == "ended").then(|| row.clone())
    })
    .await;
    let ctx = r.logs();
    let row = slot_rows(&r.pool, CONV).await.remove(0);
    assert_eq!(row.id, turn, "{ctx}");
    assert_eq!(row.end_reason.as_deref(), Some("cancelled"), "{ctx}");
    assert_eq!(row.owner, r.b_id, "taken over by B\n{ctx}");
    wait_ends(&r.adapter_b, 1).await;
    assert_eq!(ends_of(&r.adapter_b), ids(&[turn]), "{ctx}");
    assert_eq!(
        *r.adapter_b.end_errors.lock().unwrap(),
        vec!["turn_cancelled".to_string()],
        "{ctx}"
    );
    until("the audit row naming the admin", || async {
        (audit_rows(&r.pool, turn, r.admin).await == 1).then_some(())
    })
    .await;
    // The cancelled turn was never resumed: the model saw only A's held call.
    assert_eq!(r.stub.calls(), 1, "{ctx}");
    assert_eq!(running_count(&r.pool, CONV).await, 0, "{ctx}");
}

async fn delete_via(c: &Coordinator, conv: &str) {
    let mut client = ChannelServiceClient::connect(format!("http://{}", c.grpc))
        .await
        .unwrap();
    let mut req = Request::new(DeleteConversationRequest {
        conversation_ref: conv.to_string(),
    });
    req.metadata_mut()
        .insert(INSTANCE_HEADER, MetadataValue::try_from(CHAN).unwrap());
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from(CRED).unwrap());
    client.delete_conversation(req).await.unwrap();
}

async fn count(pool: &PgPool, sql: &str, conv: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(CHAN)
        .bind(conv)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_conversation_on_b_ends_a_turn_running_on_a() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    let head = say(&r, &r.adapter_a, CONV, "k-0", 1).await;
    r.stub.wait_calls(1).await;
    let queued = say(&r, &r.adapter_a, CONV, "k-1", 2).await;
    // A message that arrives through B once A holds the running turn: queued too.
    let queued_b = say(&r, &r.adapter_b, CONV, "k-2", 3).await;

    delete_via(&r.b, CONV).await;
    let ctx = r.logs();
    // Whatever remains of the turns ended `cancelled`; the conversation and every maintenance row are gone.
    let rows = slot_rows(&r.pool, CONV).await;
    for row in &rows {
        assert_eq!(
            (row.state.as_str(), row.end_reason.as_deref()),
            ("ended", Some("cancelled")),
            "{row:?}\n{ctx}"
        );
        assert!([head, queued, queued_b].contains(&row.id), "{ctx}");
    }
    assert_eq!(
        count(
            &r.pool,
            "SELECT count(*) FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
            CONV
        )
        .await,
        0,
        "{ctx}"
    );
    assert_eq!(
        count(
            &r.pool,
            "SELECT count(*) FROM turn WHERE channel_instance_id = $1 AND conversation_ref = $2 AND (kind = 'maintenance' OR state IN ('running','queued'))",
            CONV
        )
        .await,
        0,
        "{ctx}"
    );
    // The turn on A was cancelled (an End with the cancel code reached A's session), and no model call ran for the queued ones.
    until("A's turn ends cancelled", || async {
        let n = ends_of(&r.adapter_a)
            .iter()
            .filter(|e| **e == head.to_string())
            .count();
        (n >= 1).then_some(())
    })
    .await;
    assert_eq!(r.stub.calls(), 1, "{}", r.logs());
    assert_eq!(running_count(&r.pool, CONV).await, 0, "{}", r.logs());
    // The key is free again: a new message is admitted `running` at once.
    send_inbound(&r.adapter_b, CONV, "k-3").await;
    let fresh = until("a fresh turn completes after the delete", || async {
        slot_rows(&r.pool, CONV)
            .await
            .into_iter()
            .find(|x| ![head, queued, queued_b].contains(&x.id) && x.state == "ended")
    })
    .await;
    assert_eq!(
        fresh.end_reason.as_deref(),
        Some("completed"),
        "{}",
        r.logs()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drained_admitters_queued_rows_are_claimed_by_the_peer() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    let (head, q1, q2) = a_with_two_queued(&r).await;
    // The drain stand-in: A (alive, its turn held) hands its queued rows to anyone (R11 wires the real drain).
    let cleared = kubeclaw_store::turn_slot::clear_admitted_by(&r.pool, r.a_id)
        .await
        .unwrap();
    assert_eq!(cleared, 2, "{}", r.logs());
    // B claims both while the head still runs (claiming bumps the execution; A's waiters are then fenced).
    until("B claims both queued rows", || async {
        let rows = slot_rows(&r.pool, CONV).await;
        let mine = rows
            .iter()
            .filter(|x| x.state == "queued" && x.owner == r.b_id)
            .count();
        (mine == 2).then_some(())
    })
    .await;
    assert_eq!(running_never_exceeds_one(&r.pool, CONV, 50).await, 1);

    r.stub.release_first();
    wait_ended(&r, CONV, 3).await;
    let rows = slot_rows(&r.pool, CONV).await;
    let ctx = r.logs();
    assert_serial_completion(&rows, &[head, q1, q2], &ctx);
    assert_eq!(rows[0].owner, r.a_id, "the head stayed A's\n{ctx}");
    assert_eq!(rows[1].owner, r.b_id, "{ctx}");
    assert_eq!(rows[2].owner, r.b_id, "{ctx}");
    assert_eq!(r.stub.calls(), 3, "{ctx}");
    assert_eq!(r.b.metric(COMPLETED), Some(2.0), "{ctx}");
    assert_eq!(r.a.metric(COMPLETED), Some(1.0), "{ctx}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_killed_maintenance_holder_does_not_block_the_key() {
    let _s = SERIAL.lock().await;
    let mut r = rig().await;
    // A maintenance row of A (as a delete in progress holds it), inserted by the test; A dies with it.
    let holder = Uuid::new_v4();
    let new = NewTurn {
        id: holder,
        kind: TurnKind::Maintenance,
        channel_instance_id: CHAN.into(),
        conversation_ref: CONV.into(),
        principal_id: ANONYMOUS_PRINCIPAL,
        conversation_id: None,
        source_ref: Some("delete".into()),
        payload: None,
        owner: r.a_id,
        lease: Duration::from_secs(60),
        resume: None,
        admitted_by: None,
        owner_subject: None,
    };
    let mut conn = r.pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &new).await.unwrap();
    drop(conn);
    r.a.kill9();
    let ended = until("B ends the dead holder", || async {
        let rows = slot_rows(&r.pool, CONV).await;
        rows.into_iter()
            .find(|x| x.id == holder && x.state == "ended")
    })
    .await;
    assert_eq!(
        ended.end_reason.as_deref(),
        Some("interrupted"),
        "{}",
        r.logs()
    );
    // No End frame for a maintenance row, and an inbound is admitted `running` afterwards.
    let turn = say(&r, &r.adapter_b, CONV, "k-1", 2).await;
    r.stub.wait_calls(1).await;
    let row = slot_rows(&r.pool, CONV)
        .await
        .into_iter()
        .find(|x| x.id == turn)
        .unwrap();
    assert_eq!(
        (row.state.as_str(), row.owner),
        ("running", r.b_id),
        "{}",
        r.logs()
    );
    r.stub.release_first();
    wait_ended(&r, CONV, 2).await;
    wait_ends(&r.adapter_b, 1).await;
    assert_eq!(ends_of(&r.adapter_b), ids(&[turn]), "{}", r.logs());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scheduled_fire_and_an_inbound_for_one_conversation_on_two_replicas_never_overlap() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    // The schedule is claimed by the leader (whichever replica); its turn is held in the model.
    seed_due_schedule(&r.pool, CHAN, r.user, CONV, "tick").await;
    r.stub.wait_calls(1).await;
    let fired = until("the scheduled turn runs", || async {
        slot_rows(&r.pool, CONV)
            .await
            .into_iter()
            .find(|x| x.kind == "scheduled" && x.state == "running")
    })
    .await;
    // The inbound arrives on the replica that does NOT run the fire.
    let (other, other_id) = if fired.owner == r.a_id {
        (&r.adapter_b, r.b_id)
    } else {
        (&r.adapter_a, r.a_id)
    };
    let inbound = say(&r, other, CONV, "k-1", 2).await;
    let row = slot_rows(&r.pool, CONV)
        .await
        .into_iter()
        .find(|x| x.id == inbound)
        .unwrap();
    assert_eq!(
        (row.state.as_str(), row.admitted_by),
        ("queued", Some(other_id)),
        "{}",
        r.logs()
    );
    assert_eq!(running_never_exceeds_one(&r.pool, CONV, 50).await, 1);

    r.stub.release_first();
    wait_ended(&r, CONV, 2).await;
    let rows = slot_rows(&r.pool, CONV).await;
    assert_serial_completion(&rows, &[fired.id, inbound], &r.logs());
    // One fire only, never a duplicate, and the schedule recorded its turn.
    assert_eq!(
        rows.iter().filter(|x| x.kind == "scheduled").count(),
        1,
        "{}",
        r.logs()
    );
    assert_eq!(r.stub.calls(), 2, "{}", r.logs());
}
