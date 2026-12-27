//! `insert_guard_audit` (guard-hooks spec 8): one row per non-pass guard outcome, `allow` only for `result_replaced`, `reply_replaced`, `reply_rich_dropped`, `call_rewritten` and `call_asked`.
use kubeclaw_store::audit::{insert_guard_audit, insert_guard_audit_in_run, insert_guard_digest_audit, GUARD_DIGEST_REASON_PREFIX};

const REASONS: [&str; 16] = [
    "turn_denied",
    "turn_guard_failed",
    "result_denied",
    "result_replaced",
    "result_guard_failed",
    "result_ambiguous",
    "reply_denied",
    "reply_guard_failed",
    "reply_replaced",
    "reply_ambiguous",
    "reply_rich_dropped",
    "call_denied",
    "call_rewritten",
    "call_guard_failed",
    "call_ambiguous",
    "call_asked",
];

#[tokio::test]
#[allow(clippy::type_complexity)]
async fn guard_audit_writes_one_row_per_reason_with_the_right_verdict_and_prefix() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let id: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('u') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    for reason in REASONS {
        insert_guard_audit(&pool, id, "echo", reason, "t-1", "channel:chan-1")
            .await
            .unwrap();
    }
    let rows: Vec<(String, String, String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT resource, verb, verdict, reason, turn_id, via FROM authz_audit WHERE principal = $1 ORDER BY id",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), REASONS.len());
    for (row, reason) in rows.iter().zip(REASONS) {
        assert_eq!(
            row.0, "guard:echo",
            "a different prefix from capability:<name>"
        );
        assert_eq!(row.1, "invoke");
        assert_eq!(
            row.2,
            if matches!(reason, "result_replaced" | "reply_replaced" | "reply_rich_dropped" | "call_rewritten" | "call_asked") {
                "allow"
            } else {
                "deny"
            },
            "{reason}"
        );
        assert_eq!(row.3, reason);
        assert_eq!(row.4.as_deref(), Some("t-1"));
        assert_eq!(row.5.as_deref(), Some("channel:chan-1"));
    }
    let misread: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'capability:%'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(misread, 0);
}

type Row = (String, String, String, String, Option<String>, Option<String>, Option<uuid::Uuid>);

async fn rows_of(pool: &sqlx::PgPool, principal: uuid::Uuid) -> Vec<Row> {
    sqlx::query_as(
        "SELECT resource, verb, verdict, reason, turn_id, via, agent_run_id FROM authz_audit WHERE principal = $1 ORDER BY id",
    )
    .bind(principal)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn new_user(pool: &sqlx::PgPool) -> uuid::Uuid {
    sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('u') RETURNING id"#)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_digest_insert_writes_an_allow_row_with_the_suffixed_reason() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let id = new_user(&pool).await;
    let run = uuid::Uuid::new_v4();
    insert_guard_digest_audit(&pool, id, "ga", "0123456789abcdef", "t-1", "gateway:capability:x", Some(run))
        .await
        .unwrap();
    insert_guard_digest_audit(&pool, id, "ga", "0123456789abcdef", "t-2", "channel:chan-1", None)
        .await
        .unwrap();
    let reason = "call_rewritten_digest;args_sha256=0123456789abcdef";
    assert_eq!(format!("{GUARD_DIGEST_REASON_PREFIX}0123456789abcdef"), reason);
    let want = |turn: &str, via: &str, run| -> Row {
        ("guard:ga".into(), "invoke".into(), "allow".into(), reason.into(), Some(turn.into()), Some(via.into()), run)
    };
    assert_eq!(
        rows_of(&pool, id).await,
        vec![want("t-1", "gateway:capability:x", Some(run)), want("t-2", "channel:chan-1", None)]
    );
}

#[tokio::test]
async fn the_digest_insert_rejects_a_malformed_digest() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let id = new_user(&pool).await;
    for bad in ["0123456789abcde", "0123456789abcdef0", "0123456789ABCDEF", "0123456789abcdeg", ""] {
        let r = insert_guard_digest_audit(&pool, id, "ga", bad, "t-1", "v", None).await;
        assert!(r.is_err(), "{bad:?} must be refused");
    }
    assert!(rows_of(&pool, id).await.is_empty(), "nothing written for a malformed digest");
    insert_guard_digest_audit(&pool, id, "ga", "0123456789abcdef", "t-1", "v", None).await.unwrap();
    assert_eq!(rows_of(&pool, id).await.len(), 1, "positive control");
}

#[tokio::test]
async fn the_existing_reasons_still_classify_as_before() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let id = new_user(&pool).await;
    for reason in REASONS {
        insert_guard_audit(&pool, id, "echo", reason, "t-1", "v").await.unwrap();
    }
    for (row, reason) in rows_of(&pool, id).await.iter().zip(REASONS) {
        let allow = matches!(reason, "result_replaced" | "reply_replaced" | "reply_rich_dropped" | "call_rewritten" | "call_asked");
        assert_eq!(row.2, if allow { "allow" } else { "deny" }, "{reason}");
    }
    // The exact-match classifier stores a suffixed reason as `deny`; that is why the digest row has its own function.
    let other = new_user_named(&pool, "u2").await;
    insert_guard_audit_in_run(&pool, other, "echo", "call_rewritten_digest;args_sha256=0123456789abcdef", "t-1", "v", None)
        .await
        .unwrap();
    assert_eq!(rows_of(&pool, other).await[0].2, "deny");
}

async fn new_user_named(pool: &sqlx::PgPool, name: &str) -> uuid::Uuid {
    sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ($1) RETURNING id"#)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}
