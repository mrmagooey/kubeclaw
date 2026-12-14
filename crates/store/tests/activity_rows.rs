//! `turn::activity_rows` (HA R10 task 1): the turn rows the activity list shows when no hub holds them.

use chrono::{Duration as Dur, Utc};
use kubeclaw_store::turn::{activity_rows, ACTIVITY_ROWS_MAX};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use uuid::Uuid;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    conv: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&pool, "c1", "room")
        .await
        .unwrap()
        .0;
    World {
        pool,
        _g: g,
        user,
        conv,
    }
}

/// A turn row of `conv`; `ended_ago` set means ended that many seconds ago.
async fn turn_in(w: &World, conv: Uuid, kind: &str, ended_ago: Option<i64>) -> Uuid {
    let id = Uuid::new_v4();
    let (state, reason, ended) = match ended_ago {
        Some(s) => (
            "ended",
            "'completed'",
            format!("now() - interval '{s} seconds'"),
        ),
        None => ("running", "NULL", "NULL".to_string()),
    };
    sqlx::query(&format!(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, conversation_id, state, end_reason, ended_at, \
                           owner_instance, lease_until, started_at) \
         VALUES ($1, $2, 'c1', $3, $4, $5, $6, {reason}, {ended}, $7, now() + interval '1 minute', now() - interval '1 hour')"
    ))
    .bind(id)
    .bind(kind)
    .bind(format!("room-{id}"))
    .bind(w.user)
    .bind(conv)
    .bind(state)
    .bind(Uuid::new_v4())
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

fn since(secs: i64) -> chrono::DateTime<Utc> {
    Utc::now() - Dur::seconds(secs)
}

async fn ids(w: &World, conv: Option<Uuid>, exclude: &[String], limit: i64) -> Vec<Uuid> {
    let mut v: Vec<Uuid> = activity_rows(&w.pool, since(300), conv, exclude, limit)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.turn_id)
        .collect();
    v.sort();
    v
}

fn sorted(mut v: Vec<Uuid>) -> Vec<Uuid> {
    v.sort();
    v
}

#[tokio::test]
async fn activity_rows_returns_unfinished_turns_and_recently_ended_ones_only() {
    let w = world().await;
    let running = turn_in(&w, w.conv, "inbound", None).await;
    let recent = turn_in(&w, w.conv, "inbound", Some(60)).await;
    let _old = turn_in(&w, w.conv, "inbound", Some(3600)).await;
    assert_eq!(ids(&w, None, &[], 100).await, sorted(vec![running, recent]));
}

#[tokio::test]
async fn activity_rows_excludes_maintenance_rows_and_the_given_ids() {
    let w = world().await;
    let a = turn_in(&w, w.conv, "inbound", None).await;
    let b = turn_in(&w, w.conv, "scheduled", None).await;
    let _m = turn_in(&w, w.conv, "maintenance", None).await;
    let _m_ended = turn_in(&w, w.conv, "maintenance", Some(10)).await;
    assert_eq!(ids(&w, None, &[], 100).await, sorted(vec![a, b]));
    assert_eq!(ids(&w, None, &[a.to_string()], 100).await, vec![b]);
}

#[tokio::test]
async fn activity_rows_joins_owner_name_conversation_kind_and_output_settings() {
    let w = world().await;
    sqlx::query("UPDATE conversation SET kind = 2 WHERE id = $1")
        .bind(w.conv)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query(r#"UPDATE "user" SET integration = true WHERE id = $1"#)
        .bind(w.user)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query(
        r#"UPDATE channel_instance SET output = '{"tools": "full"}'::jsonb WHERE id = 'c1'"#,
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let t = turn_in(&w, w.conv, "inbound", Some(30)).await;
    let rows = activity_rows(&w.pool, since(300), None, &[], 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert_eq!(r.turn_id, t);
    assert_eq!(r.kind, "inbound");
    assert_eq!(r.principal_id, w.user);
    assert_eq!(r.owner_name.as_deref(), Some("alice"));
    assert!(r.owner_integration);
    assert_eq!(r.conversation_id, w.conv);
    assert_eq!(r.channel_instance, "c1");
    assert_eq!(r.conversation_kind, Some(2));
    assert_eq!(r.state, "ended");
    assert_eq!(r.end_reason.as_deref(), Some("completed"));
    assert!(r.ended_at.is_some());
    assert_eq!(r.output, Some(serde_json::json!({"tools": "full"})));
}

#[tokio::test]
async fn activity_rows_filters_by_conversation_and_caps_the_limit() {
    let w = world().await;
    let other = kubeclaw_store::conversation::load_or_create_conversation(&w.pool, "c1", "other")
        .await
        .unwrap()
        .0;
    let mine = turn_in(&w, w.conv, "inbound", None).await;
    let _theirs = turn_in(&w, other, "inbound", None).await;
    assert_eq!(ids(&w, Some(w.conv), &[], 100).await, vec![mine]);
    for _ in 0..3 {
        turn_in(&w, w.conv, "task_result", None).await;
    }
    assert_eq!(ids(&w, None, &[], 2).await.len(), 2);
    assert!(ids(&w, None, &[], 0).await.is_empty());
    assert_eq!(ids(&w, None, &[], i64::MAX).await.len(), 5);
    assert_eq!(ACTIVITY_ROWS_MAX, 512);
}
