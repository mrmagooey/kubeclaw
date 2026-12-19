//! `claim_due` and `running_in_conversation` (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D7; HA R4 task 2).

use chrono::{DateTime, SubsecRound, Utc};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::schedule::{claim_due, DueClaim, ScheduleId, Trigger};
use kubeclaw_store::turn::{insert_running, running_in_conversation, NewTurn, TurnKind};
use kubeclaw_test_support::fixtures::{insert_channel, insert_schedule, insert_user};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    World { pool, _g: g, user }
}

async fn due_schedule(w: &World) -> (ScheduleId, DateTime<Utc>) {
    let at = (Utc::now() - chrono::Duration::seconds(5)).trunc_subsecs(6);
    let id = insert_schedule(&w.pool, w.user, "c1", "room", "go", Trigger::OneShot(at)).await;
    (id, at)
}

#[tokio::test]
async fn claim_due_returns_the_row_and_locks_it_so_a_second_claim_is_elsewhere() {
    let w = world().await;
    let (id, at) = due_schedule(&w).await;
    let mut t1 = w.pool.begin().await.unwrap();
    let mut t2 = w.pool.begin().await.unwrap();
    match claim_due(&mut t1, id, at).await.unwrap() {
        DueClaim::Claimed(row) => {
            assert_eq!(row.id, id);
            assert_eq!(row.next_fire_at, at);
            assert_eq!(row.conversation_ref, "room");
        }
        other => panic!("expected Claimed, got {other:?}"),
    }
    assert!(matches!(
        claim_due(&mut t2, id, at).await.unwrap(),
        DueClaim::Elsewhere
    ));
    t1.rollback().await.unwrap();
    assert!(matches!(
        claim_due(&mut t2, id, at).await.unwrap(),
        DueClaim::Claimed(_)
    ));
}

#[tokio::test]
async fn claim_due_with_a_stale_next_fire_at_is_elsewhere() {
    let w = world().await;
    let (id, at) = due_schedule(&w).await;
    let mut tx = w.pool.begin().await.unwrap();
    let stale = at - chrono::Duration::seconds(60);
    assert!(matches!(
        claim_due(&mut tx, id, stale).await.unwrap(),
        DueClaim::Elsewhere
    ));
}

#[tokio::test]
async fn claim_due_of_a_cancelled_row_is_cancelled_and_of_a_failed_row_elsewhere() {
    let w = world().await;
    let (cancelled, at1) = due_schedule(&w).await;
    sqlx::query("UPDATE schedule SET cancelled_at = now(), cancelled_by = $2 WHERE id = $1")
        .bind(cancelled.0)
        .bind(w.user)
        .execute(&w.pool)
        .await
        .unwrap();
    let (failed, at2) = due_schedule(&w).await;
    sqlx::query("UPDATE schedule SET failed_reason = 'x' WHERE id = $1")
        .bind(failed.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    assert!(matches!(
        claim_due(&mut tx, cancelled, at1).await.unwrap(),
        DueClaim::Cancelled
    ));
    assert!(matches!(
        claim_due(&mut tx, failed, at2).await.unwrap(),
        DueClaim::Elsewhere
    ));
}

#[tokio::test]
async fn running_in_conversation_sees_only_running_rows_of_the_key() {
    let w = world().await;
    insert_channel(&w.pool, "c2", "none").await;
    let conv = load_or_create_conversation(&w.pool, "c1", "room")
        .await
        .unwrap()
        .0;
    let conv_other = load_or_create_conversation(&w.pool, "c1", "other")
        .await
        .unwrap()
        .0;
    let new = |kind: TurnKind, cref: &str, conv: Uuid| NewTurn {
        id: Uuid::new_v4(),
        kind,
        channel_instance_id: "c1".into(),
        conversation_ref: cref.into(),
        principal_id: w.user,
        conversation_id: Some(conv),
        source_ref: None,
        payload: None,
        owner: Uuid::new_v4(),
        lease: Duration::from_secs(60),
        resume: None,
        admitted_by: None,
        owner_subject: None,
    };
    let check = || async {
        running_in_conversation(&w.pool, "c1", "room")
            .await
            .unwrap()
    };
    assert!(!check().await);

    // A running row of another conversation does not count.
    let mut conn = w.pool.acquire().await.unwrap();
    insert_running(&mut conn, &new(TurnKind::Scheduled, "other", conv_other))
        .await
        .unwrap();
    assert!(!check().await);

    // A row of the key that is ended does not count.
    let ended = new(TurnKind::Scheduled, "room", conv);
    insert_running(&mut conn, &ended).await.unwrap();
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1",
    )
    .bind(ended.id)
    .execute(&w.pool)
    .await
    .unwrap();
    assert!(!check().await);

    // A queued row of the key does not count.
    let queued = new(TurnKind::Inbound, "room", conv);
    insert_running(&mut conn, &queued).await.unwrap();
    sqlx::query("UPDATE turn SET state = 'queued', started_at = NULL WHERE id = $1")
        .bind(queued.id)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(!check().await);

    // Every kind counts once running.
    for kind in [TurnKind::Inbound, TurnKind::Scheduled, TurnKind::TaskResult] {
        sqlx::query("UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE channel_instance_id = 'c1' AND conversation_ref = 'room' AND state = 'running'")
            .execute(&w.pool)
            .await
            .unwrap();
        assert!(!check().await);
        insert_running(&mut conn, &new(kind, "room", conv))
            .await
            .unwrap();
        assert!(check().await, "{kind:?}");
    }
}
