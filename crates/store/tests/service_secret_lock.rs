//! A service can never be left pointing at a deleted shared secret: `insert_service_locking_secret` (FOR SHARE on the secret_meta
//! row) and `lock_shared_secret_refs` (FOR UPDATE on it) serialise on that row.

use std::time::Duration;

use kubeclaw_store::secret_meta::{
    get_secret_meta, lock_shared_secret_refs, upsert_managed_secret_meta, SecretMetaRow, SecretMode,
};
use kubeclaw_store::service::{
    insert_service, insert_service_locking_secret, list_services, NewService, ServiceScope,
    ServiceStatus,
};
use kubeclaw_store::StoreError;
use serde_json::json;
use sqlx::PgPool;

fn shared(name: &str, secret: &str) -> NewService {
    NewService {
        name: name.into(),
        owner_user_id: None,
        scope: ServiceScope::Shared,
        host: "api.acme.test".into(),
        port: 443,
        path_prefix: String::new(),
        position: json!({"type": "bearer"}),
        shared_secret: Some(secret.into()),
        status: ServiceStatus::Active,
        origin_instance: None,
        origin_conversation: None,
        created_by: "admin:root".into(),
    }
}

async fn secret(pool: &PgPool, key: &str) {
    assert!(upsert_managed_secret_meta(
        pool,
        &SecretMetaRow {
            owner_user_id: None,
            key: key.into(),
            mode: SecretMode::Managed,
            external_ref: None,
            version: 1,
            updated_at: chrono::Utc::now(),
            updated_by: "test".into(),
        },
    )
    .await
    .unwrap());
}

#[tokio::test]
async fn an_insert_against_a_missing_secret_is_refused_and_writes_nothing() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let err = insert_service_locking_secret(&pool, &shared("acme", "nope"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::UnknownSecret), "{err}");
    assert!(list_services(&pool, None, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_insert_against_an_existing_secret_succeeds_and_a_template_needs_none() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    secret(&pool, "k").await;
    insert_service_locking_secret(&pool, &shared("acme", "k"))
        .await
        .unwrap();
    let tmpl = NewService {
        scope: ServiceScope::PerUser,
        shared_secret: None,
        ..shared("crm", "unused")
    };
    insert_service_locking_secret(&pool, &tmpl).await.unwrap();
    assert_eq!(list_services(&pool, None, None).await.unwrap().len(), 2);
}

/// The secret delete wins the race for the row: a service insert that arrives while the delete holds the lock must see the row gone.
#[tokio::test]
async fn a_secret_delete_in_flight_makes_a_concurrent_service_insert_fail() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    secret(&pool, "k").await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM secret_meta WHERE owner_user_id IS NULL AND key = 'k' FOR UPDATE")
        .fetch_optional(&mut *tx)
        .await
        .unwrap();
    let p2 = pool.clone();
    let insert =
        tokio::spawn(async move { insert_service_locking_secret(&p2, &shared("acme", "k")).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !insert.is_finished(),
        "the insert must wait for the row lock, not race past it"
    );
    sqlx::query("DELETE FROM secret_meta WHERE owner_user_id IS NULL AND key = 'k'")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let err = insert.await.unwrap().unwrap_err();
    assert!(matches!(err, StoreError::UnknownSecret), "{err}");
    assert!(list_services(&pool, None, None).await.unwrap().is_empty());
}

/// The service insert wins: a secret delete that arrives while the insert is uncommitted must see the new reference and keep the row.
#[tokio::test]
async fn a_service_insert_in_flight_makes_a_concurrent_secret_delete_see_the_reference() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    secret(&pool, "k").await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM secret_meta WHERE owner_user_id IS NULL AND key = 'k' FOR SHARE")
        .fetch_optional(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO service (name, scope, host, port, position, shared_secret, status, created_by) \
         VALUES ('acme', 'shared', 'api.acme.test', 443, '{\"type\":\"bearer\"}'::jsonb, 'k', 'active', 'test')",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let p2 = pool.clone();
    let delete = tokio::spawn(async move { lock_shared_secret_refs(&p2, "k", true).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !delete.is_finished(),
        "the delete must wait for the in-flight insert"
    );
    tx.commit().await.unwrap();
    let refs = delete.await.unwrap().unwrap();
    assert_eq!(
        refs.len(),
        1,
        "the delete saw the service that committed while it waited"
    );
    assert!(
        get_secret_meta(&pool, None, "k").await.unwrap().is_some(),
        "a referenced secret's row is kept"
    );
}

#[tokio::test]
async fn lock_shared_secret_refs_deletes_only_a_free_row_and_only_when_asked() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    secret(&pool, "free").await;
    assert!(lock_shared_secret_refs(&pool, "free", false)
        .await
        .unwrap()
        .is_empty());
    assert!(
        get_secret_meta(&pool, None, "free")
            .await
            .unwrap()
            .is_some(),
        "delete_if_free=false never deletes"
    );
    assert!(lock_shared_secret_refs(&pool, "free", true)
        .await
        .unwrap()
        .is_empty());
    assert!(get_secret_meta(&pool, None, "free")
        .await
        .unwrap()
        .is_none());

    secret(&pool, "used").await;
    insert_service(&pool, &shared("acme", "used"))
        .await
        .unwrap();
    assert_eq!(
        lock_shared_secret_refs(&pool, "used", true)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(get_secret_meta(&pool, None, "used")
        .await
        .unwrap()
        .is_some());
}
