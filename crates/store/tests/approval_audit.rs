//! `insert_approval_audit` (tool-approval spec 5): one row per decision, `allow` only for `approved`.

use kubeclaw_store::audit::insert_approval_audit;

const REASONS: [&str; 8] = [
    "approved",
    "declined",
    "expired",
    "no_user",
    "workload_call",
    "args_too_large",
    "prompt_failed",
    "repeat_declined",
];

#[tokio::test]
async fn approval_audit_writes_one_row_per_reason_with_the_right_verdict() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let id: uuid::Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('u') RETURNING id"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    for reason in REASONS {
        insert_approval_audit(&pool, id, "mail__send", reason, Some("t-1"), "channel:chan-1", None, None)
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
        assert_eq!(row.0, "approval:mail__send");
        assert_eq!(row.1, "invoke");
        assert_eq!(row.2, if reason == "approved" { "allow" } else { "deny" }, "{reason}");
        assert_eq!(row.3, reason);
        assert_eq!(row.4.as_deref(), Some("t-1"));
        assert_eq!(row.5.as_deref(), Some("channel:chan-1"));
    }
    insert_approval_audit(&pool, id, "mail__send", "workload_call", None, "capability:x", None, None)
        .await
        .unwrap();
    let t: Option<String> =
        sqlx::query_scalar("SELECT turn_id FROM authz_audit WHERE via = 'capability:x'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(t, None);
}
