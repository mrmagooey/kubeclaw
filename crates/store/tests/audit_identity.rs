use kubeclaw_store::audit::insert_identity_audit;

#[tokio::test]
async fn identity_audit_rows_carry_verb_invoke_the_given_principal_and_via_and_allow_a_null_principal(
) {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('aud') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    insert_identity_audit(
        &pool,
        Some(user),
        "identity:link",
        "allow",
        "redeemed;instance=dev;fingerprint=pinned;refresh=0",
        Some("channel:dev"),
    )
    .await
    .unwrap();
    insert_identity_audit(
        &pool,
        None,
        "identity:key",
        "deny",
        "unknown_kind;instance=dev",
        Some("channel:dev"),
    )
    .await
    .unwrap();
    type AuditRow = (
        Option<uuid::Uuid>,
        String,
        String,
        String,
        String,
        Option<String>,
    );
    let rows: Vec<AuditRow> = sqlx::query_as(
        "SELECT principal, verb, resource, verdict, reason, via FROM authz_audit WHERE resource LIKE 'identity:%' ORDER BY id").fetch_all(&pool).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        (
            Some(user),
            "invoke".into(),
            "identity:link".into(),
            "allow".into(),
            "redeemed;instance=dev;fingerprint=pinned;refresh=0".into(),
            Some("channel:dev".into())
        )
    );
    assert_eq!((rows[1].0, rows[1].3.as_str()), (None, "deny"));
}
