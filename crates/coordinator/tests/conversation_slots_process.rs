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

    /// Waits for the model call number `first + k` of each of `n` consecutive turns, checks that it is the ONLY call in flight (the
    /// slot admitted nobody else, whatever the replicas race) and lets it finish. Needs a gated stub.
    async fn run_serially(&self, first: usize, n: usize) {
        for k in 0..n {
            self.stub.wait_calls(first + k).await;
            let ctx = self.logs();
            assert_eq!(
                self.stub.calls(),
                first + k,
                "a second call started while one is held\n{ctx}"
            );
            assert_eq!(self.stub.in_flight(), 1, "{ctx}");
            assert_eq!(running_count(&self.pool, CONV).await, 1, "{ctx}");
            self.stub.release(1);
        }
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

impl Drop for Rig {
    /// A failing test prints both replicas' logs (every wait is a deadline panic, so this is where a timeout shows its cause).
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("---- replica logs ----\n{}", self.logs());
        }
    }
}

async fn rig() -> Rig {
    rig_with(LlmStub::start().await).await
}

/// A rig whose model holds EVERY call until the test releases it, and counts the calls in flight.
async fn gated_rig() -> Rig {
    rig_with(LlmStub::gated().await).await
}

async fn rig_with(stub: LlmStub) -> Rig {
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let admin = seed_admin(&pool).await;
    let user = insert_instance_and_user(&pool, CHAN).await;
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
    let r = gated_rig().await;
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

    r.run_serially(1, 2).await;
    wait_ended(&r, CONV, 2).await;
    assert_eq!(r.stub.max_in_flight(), 1, "{}", r.logs());
    let rows = slot_rows(&r.pool, CONV).await;
    assert_serial_completion(&rows, &[first, second], &r.logs());
    // Each End goes to the session its message arrived on: the first through A's adapter, the second through B's.
    wait_ends(&r.adapter_a, 1).await;
    wait_ends(&r.adapter_b, 1).await;
    assert_eq!(ends_of(&r.adapter_a), ids(&[first]), "{}", r.logs());
    assert_eq!(ends_of(&r.adapter_b), ids(&[second]), "{}", r.logs());
    assert_eq!(r.stub.calls(), 2, "{}", r.logs());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_order_is_the_same_whichever_replica_admitted() {
    let _s = SERIAL.lock().await;
    let r = gated_rig().await;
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

    r.run_serially(1, 5).await;
    wait_ended(&r, CONV, 5).await;
    assert_eq!(r.stub.max_in_flight(), 1, "{}", r.logs());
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
    // The End frames arrive in turn order, one per turn, each on the session its message arrived on: the head and the third and fifth
    // messages through A's adapter, the second and fourth through B's.
    wait_ends(&r.adapter_a, 3).await;
    wait_ends(&r.adapter_b, 2).await;
    assert_eq!(
        ends_of(&r.adapter_a),
        ids(&[sent[0], sent[1], sent[3]]),
        "{}",
        r.logs()
    );
    assert_eq!(
        ends_of(&r.adapter_b),
        ids(&[sent[2], sent[4]]),
        "{}",
        r.logs()
    );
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
    let r = gated_rig().await;
    let (head, q1, q2) = a_with_two_queued(&r).await;
    let order = vec![head, q1, q2];

    // A is frozen past its heartbeat window (15 s) with its model call held: B takes the running head over and starts a call of its
    // own, which the gate holds, so B is MID-CALL on the claimed head while A thaws.
    r.a.sigstop();
    until("B owns the head, execution 1", || async {
        let rows = slot_rows(&r.pool, CONV).await;
        let h = rows.first()?;
        (h.owner == r.b_id && h.execution == 1 && h.state == "running").then_some(())
    })
    .await;
    r.stub.wait_calls(2).await;
    let rows = slot_rows(&r.pool, CONV).await;
    for row in &rows {
        assert_eq!(row.owner, r.b_id, "{row:?}\n{}", r.logs());
    }
    assert_eq!(
        rows.iter().filter(|x| x.state == "queued").count(),
        2,
        "{}",
        r.logs()
    );

    // Thaw A. Its own held call is first in the gate's queue, so one permit finishes IT: A's turn tries to end the head under its old
    // fence and is refused, while B's call (number 2) is still held.
    r.a.sigcont();
    r.stub.release(1);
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
    let head_row = slot_rows(&r.pool, CONV).await.remove(0);
    assert_eq!(
        (head_row.state.as_str(), head_row.owner, head_row.execution),
        ("running", r.b_id, 1),
        "A's fenced write must not touch the head\n{ctx}"
    );
    assert_eq!(
        r.stub.calls(),
        2,
        "the thawed A started a model call\n{ctx}"
    );
    assert_eq!(r.a.metric(COMPLETED).unwrap_or(0.0), 0.0, "{ctx}");
    assert!(ends_of(&r.adapter_a).is_empty(), "{ctx}");
    assert!(ends_of(&r.adapter_b).is_empty(), "{ctx}");

    // B's call 2 (the head), then the two queued turns, each alone in the model.
    r.stub.release(1);
    r.run_serially(3, 2).await;
    wait_ended(&r, CONV, 3).await;
    let ctx = r.logs();
    let rows = slot_rows(&r.pool, CONV).await;
    assert_serial_completion(&rows, &order, &ctx);
    assert_eq!(rows.len(), 3, "{ctx}");
    for row in &rows {
        assert_eq!(row.owner, r.b_id, "{row:?}\n{ctx}");
    }
    // A's held call plus one call per turn on B; no duplicate End: B sent one per turn, A none.
    assert_eq!(r.stub.calls(), 4, "{ctx}");
    assert_eq!(r.b.metric(COMPLETED), Some(3.0), "{ctx}");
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

    // The erase's first lock is the channel instance's advisory lock (`erase_attempt`), taken AFTER the delete holds the slot. The
    // test holds it, so the delete is parked with its maintenance row in place, and observes that row.
    let mut gate = r.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel_instance:{CHAN}"))
        .execute(&mut *gate)
        .await
        .unwrap();
    let deleting = delete_via(&r.b, CONV);
    let observer = async {
        let held = until("the delete's maintenance row", || async {
            sqlx::query_as::<_, (Uuid, Option<String>, Uuid)>(
                "SELECT id, source_ref, owner_instance FROM turn \
                 WHERE channel_instance_id = $1 AND conversation_ref = $2 AND kind = 'maintenance' AND state = 'running'",
            )
            .bind(CHAN)
            .bind(CONV)
            .fetch_optional(&r.pool)
            .await
            .unwrap()
        })
        .await;
        // The turn on A is already cancelled and no model call ran for the queued ones; the delete is blocked on the lock.
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted",
        )
        .fetch_one(&r.pool)
        .await
        .unwrap();
        gate.commit().await.unwrap();
        (held, blocked)
    };
    let ((), (held, blocked)) = tokio::join!(deleting, observer);
    let ctx = r.logs();
    assert_eq!(
        (held.1.as_deref(), held.2),
        (Some("delete"), r.b_id),
        "{ctx}"
    );
    assert!(blocked >= 1, "the delete was not parked on the lock\n{ctx}");

    // The erase deletes the turn rows of the conversation (history, queued rows and the maintenance holder included), so no row
    // is left to inspect: the cancelled state is observed through the End frames instead.
    let rows = slot_rows(&r.pool, CONV).await;
    assert!(rows.is_empty(), "{rows:?}\n{ctx}");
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
    // Every turn gets exactly one End with the cancel code, each on the session its message arrived on (the head and the first queued
    // message through A's adapter, the other through B's); their order is a race between the head's cleanup and the waiters.
    wait_ends(&r.adapter_a, 2).await;
    wait_ends(&r.adapter_b, 1).await;
    let mut on_a = ends_of(&r.adapter_a);
    on_a.sort();
    let mut want_a = ids(&[head, queued]);
    want_a.sort();
    assert_eq!(on_a, want_a, "{ctx}");
    assert_eq!(ends_of(&r.adapter_b), ids(&[queued_b]), "{ctx}");
    for adapter in [&r.adapter_a, &r.adapter_b] {
        for code in adapter.end_errors.lock().unwrap().iter() {
            assert_eq!(code, "turn_cancelled", "{ctx}");
        }
    }
    assert_eq!(r.adapter_a.end_errors.lock().unwrap().len(), 2, "{ctx}");
    assert_eq!(r.adapter_b.end_errors.lock().unwrap().len(), 1, "{ctx}");
    assert_eq!(r.stub.calls(), 1, "{ctx}");

    // The key is free again: a new message through B is admitted and completes as a fresh turn of a fresh conversation.
    send_inbound(&r.adapter_b, CONV, "k-3").await;
    let fresh = until("a fresh turn completes after the delete", || async {
        slot_rows(&r.pool, CONV)
            .await
            .into_iter()
            .find(|x| x.state == "ended")
    })
    .await;
    assert_eq!(fresh.end_reason.as_deref(), Some("completed"), "{ctx}");
    assert!(![head, queued, queued_b].contains(&fresh.id), "{ctx}");
    assert_eq!(fresh.owner, r.b_id, "{}", r.logs());
    assert_eq!(
        count(
            &r.pool,
            "SELECT count(*) FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
            CONV
        )
        .await,
        1,
        "{}",
        r.logs()
    );
    until("the fresh turn's End on B", || async {
        ends_of(&r.adapter_b)
            .contains(&fresh.id.to_string())
            .then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drained_admitters_queued_rows_are_claimed_by_the_peer() {
    let _s = SERIAL.lock().await;
    let r = gated_rig().await;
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

    r.run_serially(1, 3).await;
    wait_ended(&r, CONV, 3).await;
    assert_eq!(r.stub.max_in_flight(), 1, "{}", r.logs());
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
    let r = gated_rig().await;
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

    r.run_serially(1, 2).await;
    wait_ended(&r, CONV, 2).await;
    assert_eq!(r.stub.max_in_flight(), 1, "{}", r.logs());
    let last: Option<String> = sqlx::query_scalar("SELECT last_turn_id::text FROM schedule")
        .fetch_one(&r.pool)
        .await
        .unwrap();
    assert_eq!(last, Some(fired.id.to_string()), "{}", r.logs());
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

/// `GET path` on `via`'s admin listener with `token`: `(status, body)`.
async fn admin_get(
    r: &Rig,
    via: &Coordinator,
    token: &str,
    path: &str,
) -> (u16, serde_json::Value) {
    let resp = reqwest::Client::new()
        .get(format!("http://{}{path}", via.admin))
        .bearer_auth(token)
        .send()
        .await
        .unwrap_or_else(|e| panic!("{e}\n{}", r.logs()));
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(serde_json::Value::Null))
}

/// `(id, status, cancelling)` of the turns of [`CONV`] that `via` lists, in list order.
async fn listed(r: &Rig, via: &Coordinator, token: &str) -> Vec<(String, String, bool)> {
    let (status, body) = admin_get(r, via, token, "/admin/turns?limit=200").await;
    r.check(
        status == 200,
        &format!("GET /admin/turns answered {status}: {body}"),
    );
    body["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["conversation_ref"] == CONV)
        .map(|t| {
            (
                t["id"].as_str().unwrap().to_string(),
                t["status"].as_str().unwrap().to_string(),
                t["cancelling"].as_bool().unwrap(),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_replica_lists_the_running_and_queued_turns_and_cancels_a_queued_one() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    // A runs the head (its model call is held) and holds two queued rows; B holds none of them.
    let (head, q1, q2) = a_with_two_queued(&r).await;
    let token_a = http_login(r.a.admin.parse().unwrap(), ADMIN, PASSWORD).await;
    let token_b = http_login(r.b.admin.parse().unwrap(), ADMIN, PASSWORD).await;
    let want = vec![
        (head.to_string(), "running".to_string(), false),
        (q1.to_string(), "queued".to_string(), false),
        (q2.to_string(), "queued".to_string(), false),
    ];
    assert_eq!(
        listed(&r, &r.a, &token_a).await,
        want,
        "the admitter and owner\n{}",
        r.logs()
    );
    assert_eq!(
        listed(&r, &r.b, &token_b).await,
        want,
        "a replica that holds none of them\n{}",
        r.logs()
    );
    // Paged one at a time on B, the cursor walks the same order (only the page is rendered).
    let mut walked = Vec::new();
    let mut path = "/admin/turns?limit=1".to_string();
    loop {
        let (status, body) = admin_get(&r, &r.b, &token_b, &path).await;
        assert_eq!(status, 200, "{body}");
        let items = body["items"].as_array().unwrap();
        assert!(items.len() <= 1, "{body}");
        walked.extend(items.iter().map(|t| t["id"].as_str().unwrap().to_string()));
        match body["next_cursor"].as_str() {
            Some(c) => path = format!("/admin/turns?limit=1&cursor={c}"),
            None => break,
        }
    }
    assert_eq!(walked, want.iter().map(|w| w.0.clone()).collect::<Vec<_>>());
    // One queued turn by id on the replica that does not hold it.
    let (status, one) = admin_get(&r, &r.b, &token_b, &format!("/admin/turns/{q1}")).await;
    assert_eq!(
        (status, one["status"].as_str()),
        (200, Some("queued")),
        "{one}\n{}",
        r.logs()
    );
    assert_eq!(one["user"]["id"], r.user.to_string(), "{one}");

    // A queued turn is cancelled from either replica: B (which never held it) and A (which admitted it).
    assert_eq!(cancel_via(&r, &r.b, q1).await, 202, "{}", r.logs());
    assert_eq!(cancel_via(&r, &r.a, q2).await, 202, "{}", r.logs());
    until("both queued turns to end cancelled", || async {
        let rows = slot_rows(&r.pool, CONV).await;
        let ended = rows
            .iter()
            .filter(|x| x.state == "ended" && x.end_reason.as_deref() == Some("cancelled"))
            .map(|x| x.id)
            .collect::<Vec<_>>();
        (ended == vec![q1, q2]).then_some(())
    })
    .await;
    assert_eq!(
        listed(&r, &r.b, &token_b).await,
        vec![(head.to_string(), "running".to_string(), false)],
        "{}",
        r.logs()
    );
    let (status, _) = admin_get(&r, &r.b, &token_b, &format!("/admin/turns/{q1}")).await;
    assert_eq!(status, 404, "an ended turn is not live");
    // The head is untouched and completes.
    r.stub.release_first();
    wait_ended(&r, CONV, 3).await;
    let rows = slot_rows(&r.pool, CONV).await;
    assert_eq!(
        rows[0].end_reason.as_deref(),
        Some("completed"),
        "{}",
        r.logs()
    );
    assert!(listed(&r, &r.a, &token_a).await.is_empty(), "{}", r.logs());
}
