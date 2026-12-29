//! Migration 0131 (docs/specs/2026-12-29-v2-capability-self-cancel.md 4.3): `task.cancel_note` and the relaxed
//! `task_delivery_shape` CHECK.
use sqlx::PgPool;
use uuid::Uuid;

async fn pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(4))
        .await
}

#[tokio::test]
async fn the_migration_file_is_0131_and_applied() {
    let (pool, _g) = pool().await;
    let desc: Option<String> =
        sqlx::query_scalar("SELECT description FROM _sqlx_migrations WHERE version = 131")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(desc.as_deref(), Some("task self cancel"));
    assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations/0131_task_self_cancel.sql")
        .is_file());
}

#[tokio::test]
async fn cancel_note_is_a_nullable_text_column() {
    let (pool, _g) = pool().await;
    let col: (String, String) = sqlx::query_as(
        "SELECT data_type, is_nullable FROM information_schema.columns \
         WHERE table_name = 'task' AND column_name = 'cancel_note'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(col, ("text".to_string(), "YES".to_string()));
}

/// A raw insert of a task row: `status`, `delivery`, `cancelled_by` and `note` are the columns under test; the other
/// columns the other CHECKs need follow from `status`.
async fn insert(
    pool: &PgPool,
    status: &str,
    delivery: &str,
    cancelled_by: Option<&str>,
    note: Option<&str>,
) -> Result<(), sqlx::Error> {
    let id = Uuid::new_v4();
    let principal =
        kubeclaw_test_support::fixtures::insert_user(pool, &format!("u{id}"), None, "active").await;
    kubeclaw_test_support::fixtures::insert_channel(pool, &format!("c{id}"), "none").await;
    let ended = status != "running";
    let result = matches!(status, "completed" | "failed");
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, origin_turn_id, description, deadline_at, status, delivery_status, ended_at, \
         cancelled_by, cancel_note, result_preview, result_is_error) \
         VALUES ($1, 'capability', 'echo', $2, $2, $3, $4, 'c1', 'turn-1', 'd', now() + interval '1 hour', $5, $6, \
                 CASE WHEN $7 THEN now() END, $8, $9, CASE WHEN $10 THEN 'p' END, CASE WHEN $10 THEN false END)",
    )
    .bind(id)
    .bind(format!("t-{id}"))
    .bind(principal)
    .bind(format!("c{id}"))
    .bind(status)
    .bind(delivery)
    .bind(ended)
    .bind(cancelled_by)
    .bind(note)
    .bind(result)
    .execute(pool)
    .await
    .map(|_| ())
}

fn check_violation(e: &sqlx::Error) -> bool {
    e.as_database_error().and_then(|d| d.code()).as_deref() == Some("23514")
}

#[tokio::test]
async fn the_note_check_accepts_only_a_cancelled_row_and_the_description_rule() {
    let (pool, _g) = pool().await;
    let sc = Some("capability-self:echo");
    // not on a running row
    let e = insert(&pool, "running", "none", None, Some("x"))
        .await
        .unwrap_err();
    assert!(check_violation(&e), "{e:?}");
    // not on a row that is not cancelled
    let e = insert(&pool, "timed_out", "pending", None, Some("x"))
        .await
        .unwrap_err();
    assert!(check_violation(&e), "{e:?}");
    // length bounds
    for ok in [
        "a".to_string(),
        "a".repeat(200),
        "é".repeat(200),
        "日".repeat(200),
    ] {
        insert(&pool, "cancelled", "pending", sc, Some(&ok))
            .await
            .unwrap();
    }
    for bad in [String::new(), "a".repeat(201), "é".repeat(201)] {
        let e = insert(&pool, "cancelled", "pending", sc, Some(&bad))
            .await
            .unwrap_err();
        assert!(check_violation(&e), "{} chars: {e:?}", bad.chars().count());
    }
    // control characters, the line and paragraph separators and the C1 range
    for bad in [
        "a\u{1}b",
        "a\nb",
        "a\tb",
        "a\u{7f}b",
        "a\u{85}b",
        "a\u{9f}b",
        "a\u{2028}b",
        "a\u{2029}b",
    ] {
        let e = insert(&pool, "cancelled", "pending", sc, Some(bad))
            .await
            .unwrap_err();
        assert!(check_violation(&e), "{bad:?}: {e:?}");
    }
    // a note is allowed on a cancelled row whatever its label (the shape rule is about the note, not the label)
    insert(&pool, "cancelled", "none", Some("system:x"), Some("x"))
        .await
        .unwrap();
    // NULL is always fine
    insert(&pool, "cancelled", "pending", sc, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_delivery_shape_table() {
    let (pool, _g) = pool().await;
    let statuses = ["running", "completed", "failed", "timed_out", "cancelled"];
    let deliveries = ["none", "pending", "delivered", "refused", "undeliverable"];
    let labels = [
        Some("tool:u"),
        Some("system:x"),
        Some("capability:echo"),
        Some("capability-self:echo"),
    ];
    let mut cells = 0;
    for status in statuses {
        for delivery in deliveries {
            for label in labels {
                // the other CHECKs: a cancelled row has a label and no other row has one
                let by = if status == "cancelled" { label } else { None };
                if status != "cancelled" && label != labels[0] {
                    continue;
                }
                let self_label = by.is_some_and(|l| l.starts_with("capability-self:"));
                let allowed = match status {
                    "running" => delivery == "none",
                    "cancelled" => self_label == (delivery != "none"),
                    _ => delivery != "none",
                };
                let r = insert(&pool, status, delivery, by, None).await;
                cells += 1;
                match (allowed, r) {
                    (true, Ok(())) => {}
                    (false, Err(e)) if check_violation(&e) => {}
                    (a, r) => panic!("{status}/{delivery}/{by:?}: allowed={a} got {r:?}"),
                }
            }
        }
    }
    assert_eq!(cells, 4 * 5 + 5 * 4);
}
