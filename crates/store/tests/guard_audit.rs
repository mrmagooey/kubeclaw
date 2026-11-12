//! `insert_guard_audit` (guard-hooks spec 8): one row per non-pass guard outcome, `allow` only for `result_replaced`, `reply_replaced`, `reply_rich_dropped`, `call_rewritten` and `call_asked`.
use kubeclaw_store::audit::insert_guard_audit;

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
