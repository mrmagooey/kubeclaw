//! Admin cancel as a durable row flag (HA R6, Task 4). Two admin listeners, each with its own `TurnControl` and bus, share one database:
//! a cancel through B flags the turn's row and notifies; A, which owns the row, cancels the turn in its `TurnControl` from its
//! `turn_cancel_poll`. A turn is "running on A" by a row owned by A plus a slot in A's `TurnControl` (the cancel path under test is the
//! flag and the poll, not an agent turn). Process-global state (loop names, metrics) is serialised by `SERIAL`.
mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{http_login, spawn_admin_server_with_turns};
use kubeclaw_broker::shutdown::{Shutdown, Trigger};
use kubeclaw_coordinator::signal_bus::{CancelTopic, SignalBus, Wake};
use kubeclaw_coordinator::turn::cancel_poll;
use kubeclaw_coordinator::turn::control::{
    Admission, Canceller, Denied, Entered, Owner, SlotGuard, SlotKey, TurnControl, Waiter,
};
use kubeclaw_store::turn::{
    admit_inbound_turn, end_if_owned, get, request_cancel, take_over, CancelRequest, EndReason,
    NewTurn, TurnKind, TurnRow,
};
use kubeclaw_store::{seed_admin, PrincipalId};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const OWNER_A: Uuid = Uuid::from_u128(0xa);
const OWNER_B: Uuid = Uuid::from_u128(0xb);
const POLL: Duration = Duration::from_millis(500);

async fn until<F: FnMut() -> bool>(what: &str, within: Duration, mut f: F) {
    let end = Instant::now() + within;
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// One replica: its turn table, admin listener, bus and cancel poll.
struct Replica {
    turns: Arc<TurnControl>,
    bus: Arc<SignalBus>,
    addr: std::net::SocketAddr,
    token: String,
}

struct World {
    pool: PgPool,
    _guard: kubeclaw_test_support::Guard,
    shutdown: Shutdown,
    trigger: Trigger,
    user: Uuid,
    admin: PrincipalId,
    a: Replica,
    b: Replica,
    _serial: tokio::sync::MutexGuard<'static, ()>,
}

async fn replica(w: &(PgPool, String), owner: Uuid, shutdown: &Shutdown) -> Replica {
    let (pool, url) = w;
    let turns = Arc::new(TurnControl::default());
    let addr = spawn_admin_server_with_turns(pool.clone(), turns.clone()).await;
    let bus = SignalBus::new();
    cancel_poll::spawn(
        pool.clone(),
        owner,
        turns.clone(),
        &bus,
        POLL,
        shutdown.clone(),
    );
    bus.spawn(url.clone(), shutdown.clone());
    until("the bus connects", Duration::from_secs(10), || {
        bus.connected()
    })
    .await;
    let token = http_login(addr, "root", "pw-root-admin-1").await;
    Replica {
        turns,
        bus,
        addr,
        token,
    }
}

async fn world() -> World {
    let serial = SERIAL.lock().await;
    let (url, guard) = kubeclaw_test_support::fresh_db_url().await;
    let pool = guard.connect(PgPoolOptions::new()).await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let admin = seed_admin(&pool, "root", "pw-root-admin-1").await.unwrap();
    let (trigger, shutdown) = Shutdown::channel();
    let db = (pool.clone(), url);
    let a = replica(&db, OWNER_A, &shutdown).await;
    let b = replica(&db, OWNER_B, &shutdown).await;
    World {
        pool,
        _guard: guard,
        shutdown,
        trigger,
        user,
        admin,
        a,
        b,
        _serial: serial,
    }
}

/// A turn row owned by `owner` (`running` or `queued`); `slot` also enters it in `turns`.
async fn turn(w: &World, key: &str, owner: Uuid, running: bool) -> Uuid {
    let t = NewTurn {
        id: Uuid::new_v4(),
        kind: TurnKind::Inbound,
        channel_instance_id: "c1".into(),
        conversation_ref: key.into(),
        principal_id: w.user,
        conversation_id: None,
        source_ref: None,
        payload: None,
        owner,
        lease: Duration::from_secs(60),
        resume: None,
        admitted_by: None,
        owner_subject: None,
    };
    let mut tx = w.pool.begin().await.unwrap();
    admit_inbound_turn(&mut tx, "c1", Some(key), &t, running)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    t.id
}

fn adm(w: &World, id: Uuid) -> Admission {
    Admission {
        turn_id: id.to_string(),
        owner: Owner::new(PrincipalId(w.user), ""),
        idempotency_key: None,
    }
}

fn slot(w: &World, r: &Replica, key: &str, id: Uuid) -> SlotGuard {
    match r.turns.enter(SlotKey::new("c1", key), adm(w, id)) {
        Entered::Running(g) => g,
        _ => panic!("expected an idle key"),
    }
}

fn waiter(w: &World, r: &Replica, key: &str, id: Uuid) -> Waiter {
    match r.turns.enter(SlotKey::new("c1", key), adm(w, id)) {
        Entered::Queued(q) => q,
        _ => panic!("expected a busy key"),
    }
}

async fn cancel(r: &Replica, id: Uuid) -> (u16, serde_json::Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{}/admin/turns/{id}/cancel", r.addr))
        .bearer_auth(&r.token)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(serde_json::Value::Null))
}

fn token_cancelled(r: &Replica, id: Uuid) -> bool {
    r.turns
        .running_token(&id.to_string())
        .is_some_and(|t| t.is_cancelled())
}

async fn row(w: &World, id: Uuid) -> TurnRow {
    get(&w.pool, id).await.unwrap().unwrap()
}

#[tokio::test]
async fn a_cancel_through_b_stops_a_running_turn_on_a() {
    let w = world().await;
    let id = turn(&w, "k1", OWNER_A, true).await;
    let _held = slot(&w, &w.a, "k1", id);
    let (status, body) = cancel(&w.b, id).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["id"], id.to_string());
    assert_eq!(body["status"], "running");
    assert_eq!(body["cancelling"], true);
    assert_eq!(body["user"]["username"], "alice");
    until("A cancels the turn", Duration::from_secs(10), || {
        token_cancelled(&w.a, id)
    })
    .await;
    // The flag names the admin who called B.
    assert_eq!(row(&w, id).await.cancel_requested_by, Some(w.admin.0));
    w.trigger.fire();
}

#[tokio::test]
async fn the_cancel_is_applied_by_the_poll_when_the_notify_is_dropped() {
    let w = world().await;
    w.a.bus.drop_notifications(true);
    let id = turn(&w, "k1", OWNER_A, true).await;
    let _held = slot(&w, &w.a, "k1", id);
    let (status, _) = cancel(&w.b, id).await;
    assert_eq!(status, 202);
    until("the poll cancels it", Duration::from_secs(2), || {
        token_cancelled(&w.a, id)
    })
    .await;
    w.trigger.fire();
}

#[tokio::test]
async fn a_cancel_of_a_queued_turn_flags_the_row_and_whoever_owns_it_ends_it() {
    let w = world().await;
    let running = turn(&w, "k1", OWNER_A, true).await;
    let _held = slot(&w, &w.a, "k1", running);
    let queued = turn(&w, "k1x", OWNER_A, false).await;
    // Queued behind the running turn of the same key in A's memory (one row per conversation key is also admitted above).
    let q = waiter(&w, &w.a, "k1", queued);
    let (status, body) = cancel(&w.b, queued).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["status"], "queued");
    assert!(row(&w, queued).await.cancel_requested_at.is_some());
    match tokio::time::timeout(Duration::from_secs(10), q.wait())
        .await
        .unwrap()
    {
        Err(Denied::Cancelled(Canceller::Admin(by))) => assert_eq!(by, w.admin),
        other => panic!("expected an admin cancel, got {other:?}"),
    }
    assert!(
        !token_cancelled(&w.a, running),
        "the running turn is untouched"
    );
    w.trigger.fire();
}

#[tokio::test]
async fn a_second_cancel_through_a_different_replica_answers_200() {
    let w = world().await;
    let id = turn(&w, "k1", OWNER_A, true).await;
    let _held = slot(&w, &w.a, "k1", id);
    assert_eq!(cancel(&w.b, id).await.0, 202);
    until("A cancels the turn", Duration::from_secs(10), || {
        token_cancelled(&w.a, id)
    })
    .await;
    let (status, body) = cancel(&w.b, id).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["cancelling"], true);
    let (status, _) = cancel(&w.a, id).await;
    assert_eq!(status, 200, "A already has it cancelling");
    w.trigger.fire();
}

#[tokio::test]
async fn cancel_of_an_unknown_or_ended_turn_is_still_404() {
    let w = world().await;
    assert_eq!(cancel(&w.b, Uuid::new_v4()).await.0, 404);
    let id = turn(&w, "k1", OWNER_A, true).await;
    end_if_owned(&w.pool, id, OWNER_A, EndReason::Completed)
        .await
        .unwrap();
    assert_eq!(cancel(&w.b, id).await.0, 404);
    assert_eq!(cancel(&w.a, id).await.0, 404);
    assert!(
        row(&w, id).await.cancel_requested_at.is_none(),
        "no flag on an ended row"
    );
    w.trigger.fire();
}

#[tokio::test]
async fn a_local_admin_cancel_flags_the_row_and_the_poll_is_a_no_op() {
    let w = world().await;
    let id = turn(&w, "k1", OWNER_A, true).await;
    let _held = slot(&w, &w.a, "k1", id);
    let mut sub = w.b.bus.subscribe::<CancelTopic>();
    let (status, _) = cancel(&w.a, id).await;
    assert_eq!(status, 202);
    assert!(token_cancelled(&w.a, id));
    let r = row(&w, id).await;
    assert_eq!(r.cancel_requested_by, Some(w.admin.0));
    // Exactly one notify went out.
    assert_eq!(sub.wait(Duration::from_secs(10)).await, Wake::Signal(id));
    assert!(!matches!(
        sub.wait(Duration::from_millis(700)).await,
        Wake::Signal(_)
    ));
    assert_eq!(
        cancel_poll::pass(&w.pool, OWNER_A, &w.a.turns)
            .await
            .unwrap(),
        0
    );
    w.trigger.fire();
}

#[tokio::test]
async fn a_cancel_racing_a_normal_end_writes_no_flag_on_an_ended_row() {
    let w = world().await;
    for i in 0..5 {
        let id = turn(&w, &format!("k{i}"), OWNER_A, true).await;
        let (ended, requested) = tokio::join!(
            end_if_owned(&w.pool, id, OWNER_A, EndReason::Completed),
            request_cancel(&w.pool, id, w.admin.0),
        );
        assert!(ended.unwrap());
        let r = row(&w, id).await;
        match requested.unwrap() {
            CancelRequest::NotLive => {
                assert!(r.cancel_requested_at.is_none(), "flag on an ended row")
            }
            CancelRequest::Requested(_) => {} // the cancel won the lock; the end then settled the row
            CancelRequest::AlreadyRequested(_) => panic!("first request cannot be a repeat"),
        }
    }
    w.trigger.fire();
}

#[tokio::test]
async fn a_flag_set_for_a_dead_owner_is_kept_for_the_new_owner() {
    let w = world().await;
    let id = turn(&w, "k1", OWNER_A, true).await;
    // A's replica is gone: B's poll sees nothing of A's rows, and the flag waits.
    request_cancel(&w.pool, id, w.admin.0).await.unwrap();
    take_over(&w.pool, id, OWNER_B, Duration::from_secs(60))
        .await
        .unwrap();
    let r = row(&w, id).await;
    assert!(
        r.cancel_requested_at.is_some(),
        "the flag survives the take-over"
    );
    assert_eq!(r.owner_instance, OWNER_B);
    let _held = slot(&w, &w.b, "k1", id);
    assert_eq!(
        cancel_poll::pass(&w.pool, OWNER_B, &w.b.turns)
            .await
            .unwrap(),
        1
    );
    assert!(token_cancelled(&w.b, id));
    w.trigger.fire();
    drop(w.shutdown);
}
