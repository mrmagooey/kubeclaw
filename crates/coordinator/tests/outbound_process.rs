//! Outbound delivery across REAL `kubeclaw-coordinator` binaries on one database (HA R9, Task 8): the one ordered outbox per channel
//! instance, delivered by the replica that holds the instance's current session (the alive session with the highest `attach_seq`).
//! An adapter that moves between replicas mid-turn, two adapters of one instance, revocation through the admin API, a killed or frozen
//! replica, schedules firing on the session holder, and a claimer's End. The model is the stub Anthropic server. Every wait polls a row,
//! a frame list or a flag with a deadline; every "exactly once" is asserted again after a settle window longer than the signal poll.

mod common;

use std::time::{Duration, Instant};

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use common::binary::Coordinator;
use common::llm_stub::LlmStub;
use common::process::{
    connect, connect_with, insert_instance_and_user, replica_id, seed_due_schedule, send_inbound,
    until, Adapter, CRED, START,
};
use common::{grant_role, http_login};
use kubeclaw_coordinator::turn::durable::{inbound_row, InboundTurnPayload};
use kubeclaw_proto::channel::Features;
use kubeclaw_store::fence::Fence;
use kubeclaw_store::turn as turn_store;
use sqlx::PgPool;
use uuid::Uuid;

const CHAN: &str = "chan-t";
const CONV: &str = "conv-1";
const ADMIN: &str = "admin";
const PASSWORD: &str = "admin password 123";
const FENCED: &str = "kubeclaw_turns_total{kind=\"inbound\",outcome=\"fenced\"}";

/// Longer than the 500 ms signal poll the replicas run with: a drain that was going to send a duplicate has had several chances.
const SETTLE: Duration = Duration::from_millis(2500);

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

/// Two ready replicas on one database and one channel instance; every test attaches its own adapters. [`rig`] creates the conversation
/// [`CONV`] first; [`rig_bare`] leaves it out (the first message of a brand-new conversation).
struct Rig {
    pool: PgPool,
    stub: LlmStub,
    a: Coordinator,
    b: Coordinator,
    a_id: Uuid,
    b_id: Uuid,
    user: Uuid,
    _g: kubeclaw_test_support::Guard,
}

impl Rig {
    fn logs(&self) -> String {
        format!("A:\n{}\nB:\n{}", self.a.log(), self.b.log())
    }
}

impl Drop for Rig {
    /// A failing test prints both replicas' logs (every wait is a deadline panic, so this is where a timeout shows its cause).
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("---- replica logs ----\n{}", self.logs());
        }
    }
}

async fn rig(stub: LlmStub) -> Rig {
    let r = rig_bare(stub).await;
    // The conversation exists before the first message, except in the one test that starts without it.
    kubeclaw_store::conversation::load_or_create_conversation(&r.pool, CHAN, CONV)
        .await
        .unwrap();
    r
}

/// [`rig`] without any conversation row.
async fn rig_bare(stub: LlmStub) -> Rig {
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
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
    Rig {
        pool,
        stub,
        a,
        b,
        a_id,
        b_id,
        user,
        _g: g,
    }
}

fn streaming() -> Features {
    Features {
        streaming: true,
        ..Default::default()
    }
}

fn acks() -> Features {
    Features {
        acks: true,
        ..Default::default()
    }
}

/// Every turn id, oldest first.
async fn turn_ids(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT id::text FROM turn ORDER BY created_at")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Waits for the `n`-th turn row; returns its id.
async fn nth_turn(pool: &PgPool, n: usize) -> String {
    until(&format!("turn row {n}"), || async {
        turn_ids(pool).await.get(n - 1).cloned()
    })
    .await
}

async fn turn_ended(pool: &PgPool, turn: &str) {
    until("the turn ends", || async {
        sqlx::query_scalar::<_, String>("SELECT state FROM turn WHERE id = $1::uuid")
            .bind(turn)
            .fetch_one(pool)
            .await
            .unwrap()
            .eq("ended")
            .then_some(())
    })
    .await;
}

async fn session_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM channel_session WHERE channel_instance_id = $1")
        .bind(CHAN)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn wait_sessions(pool: &PgPool, n: i64) {
    until(&format!("{n} channel_session rows"), || async {
        (session_rows(pool).await == n).then_some(())
    })
    .await;
}

/// `(state, frame is kept)` of every End row of the instance, oldest first.
async fn end_rows(pool: &PgPool) -> Vec<(String, bool)> {
    sqlx::query_as(
        "SELECT state, end_frame IS NOT NULL FROM channel_outbound \
         WHERE channel_instance_id = $1 AND kind = 'end' ORDER BY id",
    )
    .bind(CHAN)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn wait_frame(a: &Adapter, kind: &str, turn: &str) {
    until(&format!("a {kind} frame of {turn}"), || async {
        a.frames_of(kind).iter().any(|t| t == turn).then_some(())
    })
    .await;
}

fn pairs(a: &Adapter) -> Vec<(String, String)> {
    a.frames.lock().unwrap().clone()
}

fn ends_of(a: &Adapter) -> Vec<String> {
    a.ends.lock().unwrap().clone()
}

fn labels(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter()
        .map(|(k, t)| (k.to_string(), t.to_string()))
        .collect()
}

/// The adapter of the old session drops; waits until the coordinator removed its `channel_session` row.
async fn drop_session(r: &Rig, a: &Adapter, remaining: i64) {
    a.close();
    wait_sessions(&r.pool, remaining).await;
}

/// The whole of one turn on the adapter that got it: the Start first, the End last, at least one streamed chunk between and nothing else of
/// the turn, each of Start and End once.
fn assert_whole_turn(got: &[(String, String)], turn: &str, ctx: &str) {
    assert!(
        got.len() >= 3,
        "Start, a chunk and End at least: {got:?}\n{ctx}"
    );
    assert_eq!(
        got.first(),
        Some(&("start".to_string(), turn.to_string())),
        "{got:?}\n{ctx}"
    );
    assert_eq!(
        got.last(),
        Some(&("end".to_string(), turn.to_string())),
        "{got:?}\n{ctx}"
    );
    assert!(
        got[1..got.len() - 1]
            .iter()
            .all(|(k, t)| k == "chunk" && t == turn),
        "{got:?}\n{ctx}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_adapter_moved_to_b_mid_turn_gets_the_end_once() {
    let _s = SERIAL.lock().await;
    let r = rig(LlmStub::gated().await).await;
    let old = connect(&r.a.grpc, CHAN).await;
    send_inbound(&old, CONV, "k-1").await;
    r.stub.wait_calls(1).await;
    let turn = nth_turn(&r.pool, 1).await;
    wait_frame(&old, "start", &turn).await;

    // The adapter's stream to A drops mid-turn; it reconnects to B, still mid-turn.
    drop_session(&r, &old, 0).await;
    let new = connect(&r.b.grpc, CHAN).await;
    wait_sessions(&r.pool, 1).await;
    r.stub.release(1);
    turn_ended(&r.pool, &turn).await;
    until("the End reaches B's adapter", || async {
        (!ends_of(&new).is_empty()).then_some(())
    })
    .await;
    tokio::time::sleep(SETTLE).await;
    let ctx = r.logs();
    assert_eq!(ends_of(&new), vec![turn.clone()], "{ctx}");
    assert_eq!(new.frames_of("end"), vec![turn.clone()], "{ctx}");
    assert_eq!(
        pairs(&old),
        labels(&[("start", &turn)]),
        "the adapter that dropped holds nothing after its Start: no frame was sent to it once it left\n{ctx}"
    );
    assert!(ends_of(&old).is_empty(), "{ctx}");
    assert_eq!(end_rows(&r.pool).await.len(), 1, "{ctx}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_acks_adapter_moved_to_b_mid_turn_gets_the_end_until_it_acks_and_no_second_copy_after() {
    let _s = SERIAL.lock().await;
    let r = rig(LlmStub::gated().await).await;
    let old = connect_with(&r.a.grpc, CHAN, acks(), false).await;
    send_inbound(&old, CONV, "k-1").await;
    r.stub.wait_calls(1).await;
    let turn = nth_turn(&r.pool, 1).await;
    wait_frame(&old, "start", &turn).await;

    drop_session(&r, &old, 0).await;
    // The new session does not acknowledge by itself: the End row stays pending, with its frame, until the test acks.
    let new = connect_with(&r.b.grpc, CHAN, acks(), false).await;
    wait_sessions(&r.pool, 1).await;
    r.stub.release(1);
    turn_ended(&r.pool, &turn).await;
    until("the End reaches B's adapter", || async {
        (!ends_of(&new).is_empty()).then_some(())
    })
    .await;
    assert_eq!(
        end_rows(&r.pool).await,
        vec![("pending".to_string(), true)],
        "an unacked End stays stored\n{}",
        r.logs()
    );
    assert!(ends_of(&new).iter().all(|t| *t == turn));

    new.ack(&turn).await;
    until("the ack leaves a tombstone", || async {
        (end_rows(&r.pool).await == vec![("sent".to_string(), false)]).then_some(())
    })
    .await;
    let after_ack = ends_of(&new).len();

    // The adapter moves again, to A: nothing is delivered a second time, and the acked End is not resent.
    drop_session(&r, &new, 0).await;
    let third = connect_with(&r.a.grpc, CHAN, acks(), true).await;
    wait_sessions(&r.pool, 1).await;
    tokio::time::sleep(SETTLE).await;
    let ctx = r.logs();
    assert_eq!(ends_of(&new).len(), after_ack, "{ctx}");
    assert!(
        ends_of(&third).is_empty(),
        "no second copy after the ack\n{ctx}"
    );
    assert_eq!(
        end_rows(&r.pool).await,
        vec![("sent".to_string(), false)],
        "{ctx}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_is_answered_on_the_session_its_inbound_arrived_on_with_its_chunks_and_the_newer_session_gets_nothing(
) {
    let _s = SERIAL.lock().await;
    let r = rig(LlmStub::gated().await).await;
    let on_a = connect_with(&r.a.grpc, CHAN, streaming(), false).await;
    let on_b = connect_with(&r.b.grpc, CHAN, streaming(), false).await;
    wait_sessions(&r.pool, 2).await;
    send_inbound(&on_a, CONV, "k-1").await;
    r.stub.wait_calls(1).await;
    let turn = nth_turn(&r.pool, 1).await;
    wait_frame(&on_a, "start", &turn).await;
    r.stub.release(1);
    turn_ended(&r.pool, &turn).await;
    wait_frame(&on_a, "end", &turn).await;
    tokio::time::sleep(SETTLE).await;
    let ctx = r.logs();
    let (owner,): (Uuid,) = sqlx::query_as("SELECT owner_instance FROM turn WHERE id = $1::uuid")
        .bind(&turn)
        .fetch_one(&r.pool)
        .await
        .unwrap();
    assert_eq!(owner, r.a_id, "A owns the turn\n{ctx}");
    // The session the message arrived on (older, on the owner) gets the whole turn: its Start, at least one chunk and the End. The newer
    // session of the other replica, which the table calls current, gets nothing.
    assert_whole_turn(&pairs(&on_a), &turn, &ctx);
    assert!(pairs(&on_b).is_empty(), "{:?}\n{ctx}", pairs(&on_b));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_adapters_of_one_instance_on_two_replicas_each_is_answered_for_its_own_messages_and_neither_is_closed(
) {
    let _s = SERIAL.lock().await;
    let r = rig(LlmStub::gated().await).await;
    let older = connect(&r.a.grpc, CHAN).await;
    let newer = connect(&r.b.grpc, CHAN).await;
    wait_sessions(&r.pool, 2).await;
    send_inbound(&older, CONV, "k-1").await;
    r.stub.wait_calls(1).await;
    let first = nth_turn(&r.pool, 1).await;
    r.stub.release(1);
    turn_ended(&r.pool, &first).await;
    wait_frame(&older, "end", &first).await;
    tokio::time::sleep(SETTLE).await;
    let ctx = r.logs();
    assert_eq!(
        pairs(&older),
        labels(&[("start", &first), ("end", &first)]),
        "{ctx}"
    );
    // The newer session (the table's current one) is not given the older one's turn, and nothing is closed: no supersede close.
    assert!(pairs(&newer).is_empty(), "{ctx}");
    assert!(!older.is_closed() && !newer.is_closed(), "{ctx}");
    assert_eq!(session_rows(&r.pool).await, 2, "{ctx}");

    // A message that arrives on the newer session is answered on it.
    send_inbound(&newer, CONV, "k-2").await;
    r.stub.wait_calls(2).await;
    let second = nth_turn(&r.pool, 2).await;
    r.stub.release(1);
    turn_ended(&r.pool, &second).await;
    wait_frame(&newer, "end", &second).await;
    tokio::time::sleep(SETTLE).await;
    let ctx = r.logs();
    assert_eq!(
        pairs(&newer),
        labels(&[("start", &second), ("end", &second)]),
        "{ctx}"
    );
    assert_eq!(ends_of(&older), vec![first.clone()], "{ctx}");

    // The newer one goes away: the older, which was attached all along, goes on serving its own messages.
    drop_session(&r, &newer, 1).await;
    send_inbound(&older, CONV, "k-3").await;
    r.stub.wait_calls(3).await;
    let third = nth_turn(&r.pool, 3).await;
    r.stub.release(1);
    turn_ended(&r.pool, &third).await;
    wait_frame(&older, "end", &third).await;
    tokio::time::sleep(SETTLE).await;
    let ctx = r.logs();
    assert_eq!(ends_of(&older), vec![first, third], "{ctx}");
    assert_eq!(
        ends_of(&newer),
        vec![second],
        "the closed session got nothing more\n{ctx}"
    );
    assert!(!older.is_closed(), "{ctx}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_message_of_a_brand_new_conversation_streams_to_the_adapter_it_arrived_on_once() {
    let _s = SERIAL.lock().await;
    // No conversation row exists: the Start is written with the turn row alone (fix wave A3) and must still reach the origin adapter.
    let r = rig_bare(LlmStub::gated().await).await;
    let on_a = connect_with(&r.a.grpc, CHAN, streaming(), false).await;
    let on_b = connect_with(&r.b.grpc, CHAN, streaming(), false).await;
    wait_sessions(&r.pool, 2).await;
    send_inbound(&on_a, "conv-new", "k-1").await;
    r.stub.wait_calls(1).await;
    let turn = nth_turn(&r.pool, 1).await;
    wait_frame(&on_a, "start", &turn).await;
    r.stub.release(1);
    turn_ended(&r.pool, &turn).await;
    wait_frame(&on_a, "end", &turn).await;
    let once = |a: &Adapter| {
        let got = pairs(a);
        let count = |kind: &str| got.iter().filter(|(k, _)| k == kind).count();
        (count("start"), count("end"))
    };
    assert_eq!(once(&on_a), (1, 1), "{:?}", pairs(&on_a));
    tokio::time::sleep(SETTLE).await;
    let ctx = r.logs();
    assert_eq!(once(&on_a), (1, 1), "exactly once after the settle\n{ctx}");
    assert_whole_turn(&pairs(&on_a), &turn, &ctx);
    assert!(pairs(&on_b).is_empty(), "{:?}\n{ctx}", pairs(&on_b));
    assert_eq!(end_rows(&r.pool).await.len(), 1, "{ctx}");
}

async fn seed_admin(pool: &PgPool) {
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
    grant_role(
        pool,
        "user",
        &id.to_string(),
        "admin",
        "admin:channel_instances",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rotate_through_a_severs_the_adapter_on_b_within_the_poll() {
    let _s = SERIAL.lock().await;
    let r = rig(LlmStub::start().await).await;
    seed_admin(&r.pool).await;
    let on_b = connect(&r.b.grpc, CHAN).await;
    let on_a = connect(&r.a.grpc, CHAN).await;
    wait_sessions(&r.pool, 2).await;
    let token = http_login(r.a.admin.parse().unwrap(), ADMIN, PASSWORD).await;
    let resp = reqwest::Client::new()
        .post(format!(
            "http://{}/admin/channel-instances/{CHAN}/credential",
            r.a.admin
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    let rotated = Instant::now();
    // B hears the revocation by signal or by its 500 ms poll, so a few seconds is generous for the replica that did not rotate.
    until("B's adapter is severed", || async {
        on_b.is_closed().then_some(())
    })
    .await;
    let took = rotated.elapsed();
    assert!(
        took < Duration::from_secs(5),
        "severed after {took:?}\n{}",
        r.logs()
    );
    until("A's adapter is severed", || async {
        on_a.is_closed().then_some(())
    })
    .await;
    wait_sessions(&r.pool, 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kill9ed_session_replica_leaves_a_waiting_row_for_the_adapters_next_session_on_the_survivor(
) {
    let _s = SERIAL.lock().await;
    let mut r = rig(LlmStub::start().await).await;
    // B owns the turn; the instance's CURRENT session is on A (the later attach), and B holds none.
    let sender = connect(&r.b.grpc, CHAN).await;
    send_inbound(&sender, CONV, "k-1").await;
    r.stub.wait_calls(1).await;
    let turn = nth_turn(&r.pool, 1).await;
    wait_frame(&sender, "start", &turn).await;
    let on_a = connect(&r.a.grpc, CHAN).await;
    wait_sessions(&r.pool, 2).await;
    drop_session(&r, &sender, 1).await;

    // The session replica dies without a shutdown path; the turn finishes on B and its End has nowhere to go.
    r.a.kill9();
    r.stub.release_first();
    turn_ended(&r.pool, &turn).await;
    until("a waiting End row", || async {
        (end_rows(&r.pool).await == vec![("pending".to_string(), true)]).then_some(())
    })
    .await;
    tokio::time::sleep(SETTLE).await;
    assert!(ends_of(&on_a).is_empty() && ends_of(&sender).is_empty());
    assert_eq!(
        end_rows(&r.pool).await,
        vec![("pending".to_string(), true)],
        "{}",
        r.logs()
    );

    // The adapter reconnects, to the survivor: it gets the waiting End once.
    let next = connect(&r.b.grpc, CHAN).await;
    wait_frame(&next, "end", &turn).await;
    tokio::time::sleep(SETTLE).await;
    let ctx = r.logs();
    assert_eq!(ends_of(&next), vec![turn.clone()], "{ctx}");
    assert_eq!(
        end_rows(&r.pool).await,
        vec![("sent".to_string(), false)],
        "{ctx}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schedule_is_fired_by_the_replica_holding_the_adapter() {
    let _s = SERIAL.lock().await;
    let r = rig(LlmStub::gated().await).await;
    r.stub.release(8);
    let on_b = connect(&r.b.grpc, CHAN).await;
    wait_sessions(&r.pool, 1).await;
    // Freeze B right after one of its heartbeats, so its session stays alive for the whole window (alive = a heartbeat within 15 s). A,
    // which holds no session, then ticks at least once while the schedules are due; without the rule it would fire them.
    let seen = |pool: PgPool, id: Uuid| async move {
        sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
            "SELECT last_seen_at FROM coordinator_instance WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let before = seen(r.pool.clone(), r.b_id).await;
    until("a fresh heartbeat of B", || async {
        (seen(r.pool.clone(), r.b_id).await > before).then_some(())
    })
    .await;
    r.b.sigstop();
    for i in 0..2 {
        seed_due_schedule(&r.pool, CHAN, r.user, &format!("conv-s{i}"), "ping").await;
    }
    // Longer than one full schedule poll (5 s) and shorter than the 15 s a silent B stays alive.
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert!(
        turn_ids(&r.pool).await.is_empty(),
        "A holds no session and must not fire while B's session is alive\n{}",
        r.logs()
    );
    // B thaws and fires both.
    r.b.sigcont();
    nth_turn(&r.pool, 2).await;
    let turns = turn_ids(&r.pool).await;
    for turn in &turns {
        turn_ended(&r.pool, turn).await;
        wait_frame(&on_b, "end", turn).await;
    }
    tokio::time::sleep(SETTLE).await;
    let ctx = r.logs();
    let owners: Vec<Uuid> =
        sqlx::query_scalar("SELECT owner_instance FROM turn WHERE kind <> 'maintenance'")
            .fetch_all(&r.pool)
            .await
            .unwrap();
    assert_eq!(
        owners,
        vec![r.b_id; 2],
        "the replica holding the adapter fired both\n{ctx}"
    );
    assert_eq!(turn_ids(&r.pool).await, turns, "each fired once\n{ctx}");
    assert_eq!(
        on_b.frames_of("start").len() + on_b.frames_of("end").len(),
        4,
        "{:?}\n{ctx}",
        pairs(&on_b)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schedule_with_no_adapter_fires_after_ten_seconds() {
    let _s = SERIAL.lock().await;
    let r = rig(LlmStub::gated().await).await;
    r.stub.release(8);
    let id = seed_due_schedule(&r.pool, CHAN, r.user, "conv-s", "ping").await;
    let overdue = |secs: i32| {
        sqlx::query(
            "UPDATE schedule SET next_fire_at = now() - make_interval(secs => $2) WHERE id = $1",
        )
        .bind(id)
        .bind(secs)
        .execute(&r.pool)
    };
    // One second overdue, and still under ten after a window longer than one schedule poll (5 s), so both replicas ticked at least once
    // while it was due: neither may fire it yet.
    overdue(1).await.unwrap();
    tokio::time::sleep(Duration::from_millis(6000)).await;
    assert!(
        turn_ids(&r.pool).await.is_empty(),
        "a schedule due for under ten seconds waits for an adapter\n{}",
        r.logs()
    );
    // Eleven seconds overdue: past the grace a replica without a session waits before it fires on its own.
    overdue(11).await.unwrap();
    let turn = nth_turn(&r.pool, 1).await;
    turn_ended(&r.pool, &turn).await;
    tokio::time::sleep(SETTLE).await;
    let ctx = r.logs();
    assert_eq!(
        turn_ids(&r.pool).await,
        vec![turn],
        "one turn row, fired once\n{ctx}"
    );
    assert_eq!(
        end_rows(&r.pool).await.len(),
        1,
        "its End waits for an adapter\n{ctx}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resumed_turns_end_reaches_an_adapter_that_attaches_after_the_resume() {
    let _s = SERIAL.lock().await;
    let mut r = rig(LlmStub::start().await).await;
    let on_a = connect(&r.a.grpc, CHAN).await;
    send_inbound(&on_a, CONV, "k-1").await;
    r.stub.wait_calls(1).await;
    let turn = nth_turn(&r.pool, 1).await;
    r.a.kill9();
    // B resumes the dead owner's turn (its second model call is answered at once) while no adapter is attached anywhere.
    until("B completes the resumed turn", || async {
        let row: (String, Option<String>, Uuid) = sqlx::query_as(
            "SELECT state, end_reason, owner_instance FROM turn WHERE id = $1::uuid",
        )
        .bind(&turn)
        .fetch_one(&r.pool)
        .await
        .unwrap();
        (row == ("ended".into(), Some("completed".into()), r.b_id)).then_some(())
    })
    .await;
    assert!(ends_of(&on_a).is_empty());
    let late = connect(&r.b.grpc, CHAN).await;
    wait_frame(&late, "end", &turn).await;
    tokio::time::sleep(SETTLE).await;
    let ctx = r.logs();
    assert_eq!(ends_of(&late), vec![turn.clone()], "{ctx}");
    assert!(late.end_errors.lock().unwrap().is_empty(), "{ctx}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_frozen_owners_second_end_is_not_delivered_and_its_audit_is_written_once() {
    let _s = SERIAL.lock().await;
    let r = rig(LlmStub::start().await).await;
    let on_a = connect(&r.a.grpc, CHAN).await;
    send_inbound(&on_a, CONV, "k-1").await;
    r.stub.wait_calls(1).await;
    let turn = nth_turn(&r.pool, 1).await;
    wait_frame(&on_a, "start", &turn).await;
    let on_b = connect(&r.b.grpc, CHAN).await;
    wait_sessions(&r.pool, 2).await;

    // A freezes holding the turn with an admin cancel flagged on it and its lease lapsed (this replaces waiting 60 s); B takes the
    // turn over and ends it: one End, one audit.
    r.a.sigstop();
    sqlx::query(
        "UPDATE turn SET lease_until = now() - interval '1 second', cancel_requested_at = now() WHERE id = $1::uuid",
    )
    .bind(&turn)
    .execute(&r.pool)
    .await
    .unwrap();
    turn_ended(&r.pool, &turn).await;
    wait_frame(&on_b, "end", &turn).await;
    let audits = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authz_audit WHERE resource = $1")
            .bind(format!("turn:{turn}"))
            .fetch_one(&r.pool)
            .await
            .unwrap()
    };
    // The takeover audits the cancel AFTER it stored and sent the End (only a newly stored End is audited), so the row can trail the
    // frame: wait for it, then hold it to exactly one.
    let n = until("B audits the cancel", || async {
        let n = audits().await;
        (n > 0).then_some(n)
    })
    .await;
    assert_eq!(n, 1, "{}", r.logs());

    // The held call finishes and A thaws: it ends its own execution of the turn too (its End is refused, not stored or delivered).
    r.stub.release_first();
    r.a.sigcont();
    until("A counts the execution as fenced", || async {
        (r.a.metric(FENCED) == Some(1.0)).then_some(())
    })
    .await;
    tokio::time::sleep(SETTLE).await;
    let ctx = r.logs();
    assert_eq!(ends_of(&on_b), vec![turn.clone()], "{ctx}");
    assert!(ends_of(&on_a).is_empty(), "{ctx}");
    assert_eq!(end_rows(&r.pool).await.len(), 1, "{ctx}");
    assert_eq!(audits().await, 1, "the audit is written once\n{ctx}");
}

/// A `running` inbound row of a dead owner on [`CHAN`], with its lease lapsed and no resume record: the claimer settles it with an End.
async fn seed_dead_running(pool: &PgPool, user: Uuid) -> Uuid {
    let conv =
        match kubeclaw_store::conversation::claim_or_load(pool, CHAN, "conv-dead", user, true)
            .await
            .unwrap()
        {
            kubeclaw_store::conversation::Claimed::Owned(row) => row.id,
            other => panic!("{other:?}"),
        };
    let (id, dead) = (Uuid::new_v4(), Uuid::new_v4());
    let payload = InboundTurnPayload {
        owner_principal: user,
        owner_anon_subject: None,
        principal: user,
        idem: None,
        text: "gone".into(),
        attachments: vec![],
        weak_sender: None,
        direct: false,
        native_identity: "alice-native".into(),
        conversation_kind: 0,
        native_message_id: "native-1".into(),
        claim: true,
        verified_hash: kubeclaw_store::registry::hash_credential(CRED),
    };
    let row = inbound_row(dead, id, CHAN, "conv-dead", user, &payload);
    let mut tx = pool.begin().await.unwrap();
    turn_store::admit_inbound_turn(&mut tx, CHAN, None, &row, true)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let fence = Fence::fresh(id, dead);
    turn_store::null_payload(pool, &fence).await.unwrap();
    turn_store::set_conversation_id(pool, &fence, conv.0)
        .await
        .unwrap();
    sqlx::query("UPDATE turn SET lease_until = now() - interval '10 seconds', created_at = now() - interval '5 seconds' WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claimers_end_reaches_the_admitters_adapter() {
    let _s = SERIAL.lock().await;
    let r = rig(LlmStub::start().await).await;
    let on_a = connect(&r.a.grpc, CHAN).await;
    wait_sessions(&r.pool, 1).await;
    // A is frozen so that B is the only replica that can claim the dead owner's row (no race): B settles it and stores the End, and
    // when A thaws its drain delivers it to the adapter attached to A.
    r.a.sigstop();
    let turn = seed_dead_running(&r.pool, r.user).await.to_string();
    turn_ended(&r.pool, &turn).await;
    let (owner, claimed_by): (Uuid, Option<Uuid>) =
        sqlx::query_as("SELECT owner_instance, admitted_by FROM turn WHERE id = $1::uuid")
            .bind(&turn)
            .fetch_one(&r.pool)
            .await
            .unwrap();
    assert_eq!(owner, r.b_id, "B claimed it ({claimed_by:?})\n{}", r.logs());
    assert!(ends_of(&on_a).is_empty());
    r.a.sigcont();
    wait_frame(&on_a, "end", &turn).await;
    tokio::time::sleep(SETTLE).await;
    let ctx = r.logs();
    assert_eq!(ends_of(&on_a), vec![turn.clone()], "{ctx}");
    assert_eq!(end_rows(&r.pool).await.len(), 1, "{ctx}");
}
