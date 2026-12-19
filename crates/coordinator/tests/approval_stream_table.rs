//! `TableSource` against a real Postgres and a real signal bus (HA R8 Task 3): order, overlaid state, wake by signal and by poll, resyncs,
//! pruned rows and the commit-order guarantee. Races are forced with a held transaction (seen blocked in `pg_locks`), never with timing.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Duration as Dur, Utc};
use kubeclaw_broker::shutdown::{Shutdown, Trigger};
use kubeclaw_coordinator::admin::approval_stream::{
    head_and_bounds, Principals, TableItem, TableSource,
};
use kubeclaw_coordinator::signal_bus::SignalBus;
use kubeclaw_coordinator::turn::approval::{ApprovalEvent, ApprovalState, Resolution};
use kubeclaw_store::approval_event;
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const HOUR: Duration = Duration::from_secs(3600);
const WITHIN: Duration = Duration::from_secs(20);

struct World {
    pool: PgPool,
    bus: Arc<SignalBus>,
    alice: Uuid,
    bob: Uuid,
    _trigger: Trigger,
    _g: kubeclaw_test_support::Guard,
}

async fn world() -> World {
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    insert_channel(&pool, "c1", "none").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    let (trigger, shutdown) = Shutdown::channel();
    let bus = SignalBus::new();
    bus.spawn(url, shutdown);
    let deadline = Instant::now() + WITHIN;
    while !bus.connected() {
        assert!(Instant::now() < deadline, "the bus never connected");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    World {
        pool,
        bus,
        alice,
        bob,
        _trigger: trigger,
        _g: g,
    }
}

fn req(principal: Uuid) -> NewApproval {
    NewApproval {
        id: Uuid::new_v4(),
        principal,
        turn_id: "t".into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        tool: "mail__send".into(),
        source: json!({"kind": "capability", "capability": "mail"}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: "ab".repeat(32),
        rationale: None,
        expires_at: Utc::now() + Dur::minutes(5),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    }
}

async fn row(pool: &PgPool, principal: Uuid) -> Uuid {
    let r = req(principal);
    ar::insert(pool, &r).await.unwrap();
    r.id
}

fn source(w: &World, poll: Duration, after: i64, p: Principals) -> TableSource {
    TableSource::open(w.pool.clone(), &w.bus, poll, after, p)
}

async fn next(s: &mut TableSource) -> TableItem {
    tokio::time::timeout(WITHIN, s.next())
        .await
        .expect("the source yields an event")
}

fn view_id(item: &TableItem) -> Uuid {
    match &item.item {
        ApprovalEvent::Created(v) | ApprovalEvent::Resolved(v) => v.id,
    }
}

async fn all_ids(pool: &PgPool) -> Vec<u64> {
    approval_event::read_after(pool, 0, None, 10_000)
        .await
        .unwrap()
        .iter()
        .map(|e| e.id as u64)
        .collect()
}

async fn wait_blocked(pool: &PgPool) {
    let deadline = Instant::now() + WITHIN;
    loop {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if n > 0 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no writer blocked on the event lock"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_source_yields_events_in_id_order_with_the_overlaid_state() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let a = row(&w.pool, w.alice).await;
    assert!(ar::resolve_row(&w.pool, a, "approved", "api")
        .await
        .unwrap());
    let mut s = source(&w, HOUR, 0, Principals::Any);
    let (first, second) = (next(&mut s).await, next(&mut s).await);
    assert!(first.seq < second.seq);
    match (&first.item, &second.item) {
        (ApprovalEvent::Created(c), ApprovalEvent::Resolved(r)) => {
            assert_eq!(
                c.state,
                ApprovalState::Pending,
                "the created event of a decided row still renders pending"
            );
            assert_eq!((c.resolution, c.decided_at), (None, None));
            assert!(c.decided_by.is_none());
            assert_eq!(r.state, ApprovalState::Approved);
            assert_eq!(r.resolution, Some(Resolution::Api));
            assert!(r.decided_at.is_some());
            assert_eq!((c.id, r.id), (a, a));
        }
        other => panic!("created then resolved expected, got {other:?}"),
    }
}

#[tokio::test]
async fn a_source_wakes_on_the_kc_approval_signal_before_its_poll() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let mut s = source(&w, HOUR, 0, Principals::Any);
    let (pool, alice) = (w.pool.clone(), w.alice);
    let (item, id) = tokio::join!(next(&mut s), async move { row(&pool, alice).await });
    assert_eq!(view_id(&item), id);
}

#[tokio::test]
async fn a_source_is_served_by_its_poll_when_notifications_are_dropped() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    w.bus.drop_notifications(true);
    let mut s = source(&w, Duration::from_millis(500), 0, Principals::Any);
    let (pool, alice) = (w.pool.clone(), w.alice);
    let (item, id) = tokio::join!(next(&mut s), async move { row(&pool, alice).await });
    assert_eq!(view_id(&item), id);
}

#[tokio::test]
async fn a_source_never_skips_or_repeats_an_event_across_a_resync() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let mut s = source(&w, HOUR, 0, Principals::Any);
    let writers = async {
        for _ in 0..12 {
            let (a, b) = tokio::join!(row(&w.pool, w.alice), row(&w.pool, w.bob));
            ar::resolve_row(&w.pool, a, "denied", "api").await.unwrap();
            ar::resolve_row(&w.pool, b, "approved", "api")
                .await
                .unwrap();
            w.bus.bump_epoch();
        }
    };
    let reader = async {
        let mut seen = Vec::new();
        while seen.len() < 12 * 4 {
            seen.push(next(&mut s).await.seq);
        }
        seen
    };
    let ((), seen) = tokio::join!(writers, reader);
    assert_eq!(
        seen,
        all_ids(&w.pool).await,
        "exactly the committed ids, once each, in order"
    );
}

#[tokio::test]
async fn a_source_started_between_a_commit_and_its_first_read_misses_nothing() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    row(&w.pool, w.alice).await;
    let (head, _) = head_and_bounds(&w.pool).await.unwrap();
    let id = row(&w.pool, w.bob).await;
    let mut s = source(&w, HOUR, head, Principals::Any);
    let item = next(&mut s).await;
    assert_eq!((item.seq, view_id(&item)), (head as u64 + 1, id));
}

#[tokio::test]
async fn a_source_skips_an_event_whose_row_was_pruned_and_advances() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let gone = row(&w.pool, w.alice).await;
    sqlx::query("DELETE FROM approval_request WHERE id = $1")
        .bind(gone)
        .execute(&w.pool)
        .await
        .unwrap();
    let mut s = source(&w, HOUR, 0, Principals::Any);
    let kept = row(&w.pool, w.alice).await;
    let item = next(&mut s).await;
    assert_eq!(view_id(&item), kept);
    assert_eq!(item.seq, 2, "the pruned row's event 1 was skipped");
}

#[tokio::test]
async fn a_reader_never_sees_a_later_id_before_an_earlier_one() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let mut s = source(&w, HOUR, 0, Principals::Any);
    // T1 inserts and fires its deferred trigger, so it holds the global event lock without having committed.
    let first = req(w.alice);
    let mut t1 = w.pool.begin().await.unwrap();
    ar::insert_in(&mut t1, &first, None, false, None)
        .await
        .unwrap();
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *t1)
        .await
        .unwrap();
    // T2 commits on its own connection and blocks on the lock at its commit.
    let second = req(w.bob);
    let (pool, second_row) = (w.pool.clone(), second.id);
    let t2 = tokio::spawn(async move {
        ar::insert(
            &pool,
            &NewApproval {
                id: second_row,
                ..second
            },
        )
        .await
        .unwrap();
    });
    wait_blocked(&w.pool).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(300), s.next())
            .await
            .is_err(),
        "nothing is visible while the first transaction holds the lock"
    );
    t1.commit().await.unwrap();
    let (a, b) = (next(&mut s).await, next(&mut s).await);
    t2.await.unwrap();
    assert_eq!((view_id(&a), view_id(&b)), (first.id, second_row));
    assert!(a.seq < b.seq);
}

#[tokio::test]
async fn principal_filters_are_applied_in_sql() {
    let _s = SERIAL.lock().await;
    let w = world().await;
    let a = row(&w.pool, w.alice).await;
    let b = row(&w.pool, w.bob).await;
    let mut only_bob = source(&w, HOUR, 0, Principals::One(w.bob));
    assert_eq!(view_id(&next(&mut only_bob).await), b);
    let mut both = source(&w, HOUR, 0, Principals::Many(vec![w.alice, w.bob]));
    assert_eq!(
        (
            view_id(&next(&mut both).await),
            view_id(&next(&mut both).await)
        ),
        (a, b)
    );
    let mut nobody = source(&w, HOUR, 0, Principals::Many(vec![Uuid::new_v4()]));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), nobody.next())
            .await
            .is_err()
    );
    let c = row(&w.pool, w.bob).await;
    assert_eq!(
        view_id(&next(&mut only_bob).await),
        c,
        "alice's events never interleave"
    );
}
