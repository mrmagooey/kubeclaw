//! Admin session rows (HA-D19): hashed token key, database clock, expiry, revoke, prune, cascade.

use kubeclaw_store::admin_session::{issue, lookup, prune_expired, revoke, token_hash};
use kubeclaw_test_support::fixtures::insert_user;
use sqlx::Row;

#[tokio::test]
async fn issue_then_lookup_returns_the_principal_and_database_times() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let h = token_hash("tok-1");
    let before: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT now()")
        .fetch_one(&pool)
        .await
        .unwrap();
    let issued = issue(&pool, &h, user, 3600).await.unwrap();
    assert_eq!(issued.principal, user);
    assert!(issued.issued_at >= before);
    assert_eq!((issued.expires_at - issued.issued_at).num_seconds(), 3600);
    let got = lookup(&pool, &h).await.unwrap().expect("live session");
    assert_eq!(got, issued);
    assert!(lookup(&pool, &token_hash("other")).await.unwrap().is_none());
}

#[tokio::test]
async fn lookup_of_an_expired_row_is_none_before_any_prune() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let h = token_hash("old");
    sqlx::query(
        "INSERT INTO admin_session VALUES ($1, $2, now() - interval '2 hours', now() - interval '1 hour')",
    )
    .bind(&h)
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    assert!(lookup(&pool, &h).await.unwrap().is_none());
}

#[tokio::test]
async fn revoke_removes_the_row_and_a_second_revoke_is_false() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let h = token_hash("t");
    issue(&pool, &h, user, 60).await.unwrap();
    assert!(revoke(&pool, &h).await.unwrap());
    assert!(!revoke(&pool, &h).await.unwrap());
    assert!(lookup(&pool, &h).await.unwrap().is_none());
}

#[tokio::test]
async fn prune_expired_deletes_only_expired_rows_and_returns_the_count() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user = insert_user(&pool, "alice", None, "active").await;
    for i in 0..2 {
        sqlx::query(
            "INSERT INTO admin_session VALUES ($1, $2, now() - interval '2 hours', now() - interval '1 hour')",
        )
        .bind(token_hash(&format!("old{i}")))
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    }
    let live = token_hash("live");
    issue(&pool, &live, user, 3600).await.unwrap();
    assert_eq!(prune_expired(&pool).await.unwrap(), 2);
    assert!(lookup(&pool, &live).await.unwrap().is_some());
    assert_eq!(prune_expired(&pool).await.unwrap(), 0);
}

#[tokio::test]
async fn deleting_the_user_cascades_to_its_sessions() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let h = token_hash("t");
    issue(&pool, &h, user, 60).await.unwrap();
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    assert!(lookup(&pool, &h).await.unwrap().is_none());
}

#[tokio::test]
async fn the_stored_key_is_the_sha256_digest_not_the_token() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let token = "0123456789abcdef0123456789abcdef";
    let h = token_hash(token);
    assert_eq!(h.len(), 32);
    assert_ne!(h, token.as_bytes());
    issue(&pool, &h, user, 60).await.unwrap();
    let row = sqlx::query("SELECT token_hash, principal::text AS p FROM admin_session")
        .fetch_one(&pool)
        .await
        .unwrap();
    let stored: Vec<u8> = row.get("token_hash");
    assert_eq!(stored, h);
    let as_text = String::from_utf8_lossy(&stored).into_owned() + &row.get::<String, _>("p");
    assert!(!as_text.contains(token));
    assert!(!stored.windows(token.len()).any(|w| w == token.as_bytes()));
}
