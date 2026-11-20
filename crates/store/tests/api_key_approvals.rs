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
        Some(KeyAuth { user_id: user, approvals: false })
    );
    assert_eq!(
        api_key::authenticate_key(&pool, &flagged).await.unwrap(),
        Some(KeyAuth { user_id: user, approvals: true })
    );
    assert_eq!(api_key::authenticate(&pool, &flagged).await.unwrap(), Some(user));
    assert_eq!(api_key::authenticate_key(&pool, &api_key::generate().plaintext).await.unwrap(), None);
}
