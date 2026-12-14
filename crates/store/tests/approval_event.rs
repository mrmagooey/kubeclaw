//! `kubeclaw_store::approval_event`: the reader, `head`, `bounds` and the prune (migration 0116).

use chrono::{Duration as Dur, Utc};
use kubeclaw_store::approval_event::{self, EventKind};
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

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

#[tokio::test]
async fn read_after_returns_ascending_ids_with_a_limit_and_a_principal_filter() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    let a = row(&pool, alice).await;
    let b = row(&pool, bob).await;
    assert!(ar::resolve_row(&pool, a, "approved", "api").await.unwrap());

    let all = approval_event::read_after(&pool, 0, None, 100)
        .await
        .unwrap();
    assert_eq!(all.len(), 3);
    assert!(all.windows(2).all(|w| w[0].id < w[1].id));
    assert_eq!(all[2].kind, EventKind::Resolved);
    assert_eq!(all[2].state, "approved");
    assert_eq!(all[2].resolution.as_deref(), Some("api"));
    assert!(all[2].decided_at.is_some());
    assert_eq!(all[0].decided_at, None);

    let two = approval_event::read_after(&pool, 0, None, 2).await.unwrap();
    assert_eq!(two.len(), 2);
    let rest = approval_event::read_after(&pool, two[1].id, None, 2)
        .await
        .unwrap();
    assert_eq!(rest, all[2..].to_vec());

    let only_bob = approval_event::read_after(&pool, 0, Some(&[bob]), 100)
        .await
        .unwrap();
    assert_eq!(only_bob.len(), 1);
    assert_eq!(only_bob[0].approval_id, b);
    assert_eq!(only_bob[0].principal, bob);
    let none = approval_event::read_after(&pool, 0, Some(&[]), 100)
        .await
        .unwrap();
    assert!(none.is_empty());
}

#[tokio::test]
async fn head_is_zero_on_an_empty_table_and_the_last_assigned_id_after_a_prune() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    assert_eq!(approval_event::head(&pool).await.unwrap(), 0);
    let a = row(&pool, alice).await;
    ar::resolve_row(&pool, a, "denied", "api").await.unwrap();
    assert_eq!(approval_event::head(&pool).await.unwrap(), 2);
    sqlx::query("UPDATE approval_event SET created_at = now() - interval '40 days'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE approval_request SET decided_at = now() - interval '40 days'")
        .execute(&pool)
        .await
        .unwrap();
    ar::prune_resolved_older_than(&pool, Duration::from_secs(30 * 86400))
        .await
        .unwrap();
    assert_eq!(
        approval_event::bounds(&pool, RETENTION).await.unwrap(),
        None
    );
    assert_eq!(approval_event::head(&pool).await.unwrap(), 2);
}

const RETENTION: Duration = Duration::from_secs(30 * 86400);

#[tokio::test]
async fn bounds_report_the_oldest_held_id() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    assert_eq!(
        approval_event::bounds(&pool, RETENTION).await.unwrap(),
        None
    );
    let a = row(&pool, alice).await;
    ar::resolve_row(&pool, a, "denied", "api").await.unwrap();
    let _b = row(&pool, alice).await;
    assert_eq!(
        approval_event::bounds(&pool, RETENTION).await.unwrap(),
        Some((1, 3))
    );
    sqlx::query("UPDATE approval_event SET created_at = now() - interval '40 days' WHERE id <= 2")
        .execute(&pool)
        .await
        .unwrap();
    approval_event::prune_older_than(&pool, Duration::from_secs(30 * 86400))
        .await
        .unwrap();
    assert_eq!(
        approval_event::bounds(&pool, RETENTION).await.unwrap(),
        Some((3, 3))
    );
}

#[tokio::test]
async fn prune_older_than_removes_events_with_the_resolved_rows_in_batches() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    // 5003 old events of resolved or pruned rows (more than one batch), one old event of a pending row, one fresh event
    sqlx::query(
        "INSERT INTO approval_event (id, approval_id, kind, principal, created_at, payload) \
         SELECT nextval('approval_event_id_seq'), gen_random_uuid(), 'created', $1, now() - interval '40 days', '{}'::jsonb \
         FROM generate_series(1, 5003)",
    )
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();
    let pending = row(&pool, alice).await;
    sqlx::query(
        "UPDATE approval_event SET created_at = now() - interval '40 days' WHERE approval_id = $1",
    )
    .bind(pending)
    .execute(&pool)
    .await
    .unwrap();
    let fresh = row(&pool, alice).await;
    ar::resolve_row(&pool, fresh, "denied", "api")
        .await
        .unwrap();

    let n = approval_event::prune_older_than(&pool, Duration::from_secs(30 * 86400))
        .await
        .unwrap();
    assert_eq!(n, 5003, "a pending row's old event is kept");
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT approval_id FROM approval_event ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(left, vec![pending, fresh, fresh]);
}

#[tokio::test]
async fn bounds_ignore_old_events_the_pruner_kept_for_a_pending_request() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let _pending = row(&pool, alice).await; // event 1, stays pending
    let done = row(&pool, alice).await; // event 2
    ar::resolve_row(&pool, done, "denied", "api").await.unwrap(); // event 3
    sqlx::query("UPDATE approval_event SET created_at = now() - interval '40 days'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE approval_request SET decided_at = now() - interval '40 days' WHERE state <> 'pending'")
        .execute(&pool)
        .await
        .unwrap();
    ar::prune_resolved_older_than(&pool, RETENTION)
        .await
        .unwrap();
    approval_event::prune_older_than(&pool, RETENTION)
        .await
        .unwrap();
    let _fresh = row(&pool, alice).await; // event 4
    assert_eq!(
        approval_event::bounds(&pool, RETENTION).await.unwrap(),
        Some((4, 4)),
        "the kept event 1 is not the low bound: 2 and 3 were pruned after it"
    );
}
