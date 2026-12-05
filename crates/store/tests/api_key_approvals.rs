//! The `approvals` flag on admin API keys (docs/specs/2026-11-20-v2-structured-approvals.md section 4.7).

use kubeclaw_store::api_key::{self, CreateOutcome, KeyAuth};

#[tokio::test]
async fn authenticate_key_reports_the_approvals_flag() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user: uuid::Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('alice') RETURNING id"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    let CreateOutcome::Created { row: plain_row, plaintext: plain } =
        api_key::create(&pool, user, "plain", None).await.unwrap()
    else {
        panic!("plain key not created")
    };
    let CreateOutcome::Created { row: flagged_row, plaintext: flagged } =
        api_key::create_with_approvals(&pool, user, "flagged", None, true).await.unwrap()
    else {
        panic!("flagged key not created")
    };
    assert!(!plain_row.approvals);
    assert!(flagged_row.approvals);
    assert_eq!(
        api_key::authenticate_key(&pool, &plain).await.unwrap(),
        Some(KeyAuth { user_id: user, approvals: false, key_id: plain_row.id, scoped: false })
    );
    assert_eq!(
        api_key::authenticate_key(&pool, &flagged).await.unwrap(),
        Some(KeyAuth { user_id: user, approvals: true, key_id: flagged_row.id, scoped: false })
    );
    assert_eq!(api_key::authenticate(&pool, &flagged).await.unwrap(), Some(user));
    assert_eq!(api_key::authenticate_key(&pool, &api_key::generate().plaintext).await.unwrap(), None);

    // A tool-call key (migration 0100): the scope is stored, reported by `authenticate_key` and read back by id; never with approvals.
    let scope = vec!["http_get".to_string(), "other".to_string()];
    let CreateOutcome::Created { row: scoped_row, plaintext: scoped } =
        api_key::create_scoped(&pool, user, "scoped", None, &scope).await.unwrap()
    else {
        panic!("scoped key not created")
    };
    assert_eq!(scoped_row.tool_scope.as_deref(), Some(scope.as_slice()));
    assert_eq!(
        api_key::authenticate_key(&pool, &scoped).await.unwrap(),
        Some(KeyAuth { user_id: user, approvals: false, key_id: scoped_row.id, scoped: true })
    );
    assert_eq!(api_key::tool_scope(&pool, scoped_row.id).await.unwrap(), Some(scope));
    assert_eq!(api_key::tool_scope(&pool, plain_row.id).await.unwrap(), None);
    assert_eq!(api_key::tool_scope(&pool, uuid::Uuid::new_v4()).await.unwrap(), None);
    assert!(api_key::create_scoped(&pool, user, "empty", None, &[]).await.is_err());
    let too_many: Vec<String> = (0..65).map(|i| format!("t{i}")).collect();
    assert!(api_key::create_scoped(&pool, user, "many", None, &too_many).await.is_err());
    // The column's own CHECK refuses a scope on an approvals key, whatever the caller does.
    let both = sqlx::query("UPDATE admin_api_key SET tool_scope = ARRAY['x'] WHERE id = $1").bind(flagged_row.id).execute(&pool).await;
    assert!(both.is_err(), "the CHECK must refuse approvals together with a tool scope");
}
