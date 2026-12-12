//! The turn cancel flag (HA-D10): `request_cancel` and `list_cancel_requested`.

use kubeclaw_store::signal::{Channel, Event, Listener};
use kubeclaw_store::turn::*;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const A: Uuid = Uuid::from_u128(1);
const B: Uuid = Uuid::from_u128(2);

struct World {
    pool: PgPool,
    g: kubeclaw_test_support::Guard,
    user: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    World { pool, g, user }
}

async fn add(w: &World, key: &str, owner: Uuid, running: bool) -> Uuid {
    let t = NewTurn {
        id: Uuid::new_v4(),
        kind: TurnKind::Inbound,
        channel_instance_id: "c1".into(),
        conversation_ref: key.into(),
        principal_id: w.user,
        conversation_id: None,
        source_ref: None,
        payload: Some(json!({"text": "hello"})),
        owner,
        lease: LEASE,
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

/// Drains the listener's pending cancel notifications (waits `settle` for stragglers).
async fn cancels(l: &mut Listener, settle: Duration) -> Vec<String> {
    let mut got = Vec::new();
    while let Ok(r) = tokio::time::timeout(settle, l.recv()).await {
        if let Event::Notification {
            channel: Channel::Cancel,
            payload,
        } = r.unwrap()
        {
            got.push(payload);
        }
    }
    got
}

#[tokio::test]
async fn request_cancel_sets_the_flag_and_notifies_once() {
    let w = world().await;
    let id = add(&w, "r1", A, true).await;
    let mut l = Listener::connect(w.g.url()).await.unwrap();
    let by = w.user;
    let CancelRequest::Requested(row) = request_cancel(&w.pool, id, by).await.unwrap() else {
        panic!("expected Requested");
    };
    assert!(row.cancel_requested_at.is_some());
    assert_eq!(row.cancel_requested_by, Some(by));
    let got = cancels(&mut l, Duration::from_millis(500)).await;
    assert_eq!(got, vec![id.to_string()]);
    let stored = get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(stored.cancel_requested_by, Some(by));
}

#[tokio::test]
async fn a_second_request_keeps_the_first_requester_and_does_not_notify() {
    let w = world().await;
    let id = add(&w, "r1", A, true).await;
    let first = w.user;
    let second = Uuid::new_v4();
    let CancelRequest::Requested(r1) = request_cancel(&w.pool, id, first).await.unwrap() else {
        panic!("expected Requested");
    };
    let mut l = Listener::connect(w.g.url()).await.unwrap();
    let CancelRequest::AlreadyRequested(r2) = request_cancel(&w.pool, id, second).await.unwrap()
    else {
        panic!("expected AlreadyRequested");
    };
    assert_eq!(r2.cancel_requested_by, Some(first));
    assert_eq!(r2.cancel_requested_at, r1.cancel_requested_at);
    assert!(cancels(&mut l, Duration::from_millis(500)).await.is_empty());
}

#[tokio::test]
async fn request_cancel_of_an_ended_turn_is_not_live_and_writes_nothing() {
    let w = world().await;
    let id = add(&w, "r1", A, true).await;
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1",
    )
    .bind(id)
    .execute(&w.pool)
    .await
    .unwrap();
    let mut l = Listener::connect(w.g.url()).await.unwrap();
    assert!(matches!(
        request_cancel(&w.pool, id, w.user).await.unwrap(),
        CancelRequest::NotLive
    ));
    assert!(matches!(
        request_cancel(&w.pool, Uuid::new_v4(), w.user)
            .await
            .unwrap(),
        CancelRequest::NotLive
    ));
    let row = get(&w.pool, id).await.unwrap().unwrap();
    assert!(row.cancel_requested_at.is_none() && row.cancel_requested_by.is_none());
    assert!(cancels(&mut l, Duration::from_millis(500)).await.is_empty());
}

#[tokio::test]
async fn request_cancel_of_a_queued_turn_flags_it() {
    let w = world().await;
    let id = add(&w, "r1", A, false).await;
    let queued = get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(queued.state, TurnState::Queued);
    assert!(matches!(
        request_cancel(&w.pool, id, w.user).await.unwrap(),
        CancelRequest::Requested(_)
    ));
}

#[tokio::test]
async fn list_cancel_requested_returns_only_own_unfinished_flagged_rows() {
    let w = world().await;
    let mine_old = add(&w, "r1", A, true).await;
    let mine_new = add(&w, "r2", A, true).await;
    let unflagged = add(&w, "r3", A, true).await;
    let theirs = add(&w, "r4", B, true).await;
    let ended = add(&w, "r5", A, true).await;
    for id in [mine_new, mine_old, theirs, ended] {
        request_cancel(&w.pool, id, w.user).await.unwrap();
    }
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1",
    )
    .bind(ended)
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE turn SET cancel_requested_at = now() - interval '1 hour' WHERE id = $1")
        .bind(mine_old)
        .execute(&w.pool)
        .await
        .unwrap();
    let rows = list_cancel_requested(&w.pool, A, None, 10).await.unwrap();
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    assert_eq!(ids, vec![mine_old, mine_new]);
    assert!(!ids.contains(&unflagged));
    let limited = list_cancel_requested(&w.pool, A, None, 1).await.unwrap();
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].id, mine_old);
    let key = (limited[0].cancel_requested_at, limited[0].id);
    let next = list_cancel_requested(&w.pool, A, Some(key), 1)
        .await
        .unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].id, mine_new, "the page after the cursor");
    let key = (next[0].cancel_requested_at, next[0].id);
    assert!(list_cancel_requested(&w.pool, A, Some(key), 1)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn the_cancel_flag_survives_take_over() {
    let w = world().await;
    let id = add(&w, "r1", A, true).await;
    request_cancel(&w.pool, id, w.user).await.unwrap();
    assert!(take_over(&w.pool, id, B, LEASE).await.unwrap());
    let row = get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(row.owner_instance, B);
    assert!(row.cancel_requested_at.is_some());
    assert_eq!(row.cancel_requested_by, Some(w.user));
    let mine = list_cancel_requested(&w.pool, B, None, 10).await.unwrap();
    assert_eq!(mine.len(), 1);
}

#[tokio::test]
async fn two_racing_requests_yield_one_requested_one_already_and_one_notification() {
    let w = world().await;
    let id = add(&w, "r1", A, true).await;
    let mut l = Listener::connect(w.g.url()).await.unwrap();
    let other = Uuid::new_v4();
    let (a, b) = tokio::join!(
        request_cancel(&w.pool, id, w.user),
        request_cancel(&w.pool, id, other)
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    let requested = [&a, &b]
        .iter()
        .filter(|r| matches!(r, CancelRequest::Requested(_)))
        .count();
    let already = [&a, &b]
        .iter()
        .filter(|r| matches!(r, CancelRequest::AlreadyRequested(_)))
        .count();
    assert_eq!((requested, already), (1, 1));
    let winner = [a, b]
        .into_iter()
        .find_map(|r| match r {
            CancelRequest::Requested(row) => Some(row),
            _ => None,
        })
        .unwrap();
    let stored = get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(stored.cancel_requested_by, winner.cancel_requested_by);
    assert_eq!(
        cancels(&mut l, Duration::from_millis(500)).await,
        vec![id.to_string()]
    );
}

#[tokio::test]
async fn a_cancel_racing_a_turn_end_never_flags_an_ended_row() {
    let w = world().await;
    let id = add(&w, "r1", A, true).await;
    let f = kubeclaw_store::fence::Fence {
        turn: id,
        owner: A,
        execution: 0,
    };
    let (req, ended) = tokio::join!(
        request_cancel(&w.pool, id, w.user),
        end(&w.pool, &f, EndReason::Completed)
    );
    assert!(ended.unwrap(), "the end is never refused by the flag");
    let row = get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(row.state, TurnState::Ended);
    match req.unwrap() {
        CancelRequest::Requested(_) => assert!(row.cancel_requested_at.is_some()),
        CancelRequest::NotLive => assert!(row.cancel_requested_at.is_none()),
        CancelRequest::AlreadyRequested(_) => panic!("first request cannot be already"),
    }
}
