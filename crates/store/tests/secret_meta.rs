use chrono::Utc;
use kubeclaw_store::secret_meta::*;
use kubeclaw_store::service::*;
use kubeclaw_test_support::fixtures::insert_user;
use serde_json::json;
use uuid::Uuid;

/// Test-only: inserts the row or replaces the existing (owner, key) row wholesale. The arbiter is the named constraint because
/// the unique key is `NULLS NOT DISTINCT` (one shared row per key).
async fn upsert_secret_meta(pool: &sqlx::PgPool, row: &SecretMetaRow) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO secret_meta (owner_user_id, key, mode, external_ref, version, updated_at, updated_by) \
         VALUES ($1, $2, $3, $4, $5, now(), $6) \
         ON CONFLICT ON CONSTRAINT secret_meta_owner_key_uq DO UPDATE SET \
             mode = EXCLUDED.mode, external_ref = EXCLUDED.external_ref, version = EXCLUDED.version, \
             updated_at = now(), updated_by = EXCLUDED.updated_by",
    )
    .bind(row.owner_user_id)
    .bind(&row.key)
    .bind(row.mode.as_str())
    .bind(&row.external_ref)
    .bind(row.version)
    .bind(&row.updated_by)
    .execute(pool)
    .await?;
    Ok(())
}

fn managed(owner: Option<Uuid>, key: &str, version: i64) -> SecretMetaRow {
    SecretMetaRow {
        owner_user_id: owner,
        key: key.into(),
        mode: SecretMode::Managed,
        external_ref: None,
        version,
        updated_at: Utc::now(),
        updated_by: "admin:root".into(),
    }
}

fn external(key: &str, r: &str) -> SecretMetaRow {
    SecretMetaRow {
        mode: SecretMode::External,
        external_ref: Some(r.into()),
        ..managed(None, key, 1)
    }
}

#[tokio::test]
async fn upsert_and_get_round_trip_a_shared_managed_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    upsert_secret_meta(&pool, &managed(None, "acme-key", 1))
        .await
        .unwrap();
    let got = get_secret_meta(&pool, None, "acme-key")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.owner_user_id, None);
    assert_eq!(got.mode, SecretMode::Managed);
    assert_eq!(got.external_ref, None);
    assert_eq!(got.version, 1);
    assert_eq!(got.updated_by, "admin:root");
    assert!(get_secret_meta(&pool, None, "absent")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn upsert_replaces_the_row_for_the_same_owner_and_key_including_a_null_owner() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    upsert_secret_meta(&pool, &managed(None, "acme-key", 1))
        .await
        .unwrap();
    let mut second = managed(None, "acme-key", 2);
    second.updated_by = "admin:other".into();
    upsert_secret_meta(&pool, &second).await.unwrap();
    let rows = list_secret_meta(&pool, Some(None)).await.unwrap();
    assert_eq!(rows.len(), 1, "NULLS NOT DISTINCT: one row per (NULL, key)");
    assert_eq!(rows[0].version, 2);
    assert_eq!(rows[0].updated_by, "admin:other");

    // Re-registering as external flips the mode on the same row.
    upsert_secret_meta(&pool, &external("acme-key", "k8s:creds#token"))
        .await
        .unwrap();
    let flipped = get_secret_meta(&pool, None, "acme-key")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(flipped.mode, SecretMode::External);
    assert_eq!(flipped.external_ref.as_deref(), Some("k8s:creds#token"));
}

#[tokio::test]
async fn shared_and_per_user_rows_with_the_same_key_are_independent() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    let key = "00000000-0000-0000-0000-0000000000aa";
    upsert_secret_meta(&pool, &managed(None, key, 1))
        .await
        .unwrap();
    upsert_secret_meta(&pool, &managed(Some(alice), key, 7))
        .await
        .unwrap();
    upsert_secret_meta(&pool, &managed(Some(bob), key, 9))
        .await
        .unwrap();
    assert_eq!(
        get_secret_meta(&pool, Some(alice), key)
            .await
            .unwrap()
            .unwrap()
            .version,
        7
    );
    assert_eq!(
        get_secret_meta(&pool, Some(bob), key)
            .await
            .unwrap()
            .unwrap()
            .version,
        9
    );
    assert_eq!(list_secret_meta(&pool, None).await.unwrap().len(), 3);
    assert_eq!(list_secret_meta(&pool, Some(None)).await.unwrap().len(), 1);
    assert_eq!(
        list_secret_meta(&pool, Some(Some(alice)))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn check_constraints_pair_mode_with_external_ref_and_confine_users_to_managed() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;

    let external_without_ref = SecretMetaRow {
        external_ref: None,
        ..external("k", "k8s:a#b")
    };
    let err = upsert_secret_meta(&pool, &external_without_ref)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("secret_meta_external_iff_ref"),
        "{err}"
    );

    let managed_with_ref = SecretMetaRow {
        external_ref: Some("k8s:a#b".into()),
        ..managed(None, "k", 1)
    };
    let err = upsert_secret_meta(&pool, &managed_with_ref)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("secret_meta_external_iff_ref"),
        "{err}"
    );

    let user_external = SecretMetaRow {
        owner_user_id: Some(alice),
        ..external("k", "k8s:a#b")
    };
    let err = upsert_secret_meta(&pool, &user_external).await.unwrap_err();
    assert!(
        err.to_string().contains("secret_meta_user_managed_only"),
        "{err}"
    );
}

#[tokio::test]
async fn the_key_check_rejects_path_like_and_oversized_keys() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let oversized = "k".repeat(129);
    for bad in [
        "",
        "a/b",
        "../x",
        "a..b",
        ".hidden",
        "-lead",
        "has space",
        oversized.as_str(),
    ] {
        let err = upsert_secret_meta(&pool, &managed(None, bad, 1))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("secret_meta_key_check"),
            "{bad:?}: {err}"
        );
    }
    upsert_secret_meta(&pool, &managed(None, "ok_key-1.2", 1))
        .await
        .unwrap();
}

#[tokio::test]
async fn delete_secret_meta_reports_whether_a_row_was_deleted() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    upsert_secret_meta(&pool, &managed(None, "k", 1))
        .await
        .unwrap();
    assert!(delete_secret_meta(&pool, None, "k").await.unwrap());
    assert!(!delete_secret_meta(&pool, None, "k").await.unwrap());
}

#[tokio::test]
async fn services_referencing_shared_secret_lists_every_service_using_the_key() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    upsert_secret_meta(&pool, &managed(None, "shared-1", 1))
        .await
        .unwrap();
    let mk = |name: &str, secret: &str| NewService {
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
    };
    let a = insert_service(&pool, &mk("svc-a", "shared-1"))
        .await
        .unwrap();
    let b = insert_service(&pool, &mk("svc-b", "shared-1"))
        .await
        .unwrap();
    insert_service(&pool, &mk("svc-c", "shared-2"))
        .await
        .unwrap();
    let mut got = services_referencing_shared_secret(&pool, "shared-1")
        .await
        .unwrap();
    got.sort();
    let mut want = vec![a.id, b.id];
    want.sort();
    assert_eq!(got, want);
    assert!(services_referencing_shared_secret(&pool, "nothing")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn managed_upsert_never_overwrites_an_external_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    assert!(upsert_managed_secret_meta(&pool, &managed(None, "k", 1))
        .await
        .unwrap());
    assert!(
        upsert_managed_secret_meta(&pool, &managed(None, "k", 2))
            .await
            .unwrap(),
        "a managed row updates in place"
    );
    assert_eq!(
        get_secret_meta(&pool, None, "k")
            .await
            .unwrap()
            .unwrap()
            .version,
        2
    );

    upsert_external_secret_meta(&pool, "e", "k8s:a#b", "admin:root")
        .await
        .unwrap()
        .unwrap();
    assert!(
        !upsert_managed_secret_meta(&pool, &managed(None, "e", 5))
            .await
            .unwrap(),
        "an external pointer owns the name"
    );
    let e = get_secret_meta(&pool, None, "e").await.unwrap().unwrap();
    assert_eq!(e.mode, SecretMode::External);
    assert_eq!(e.external_ref.as_deref(), Some("k8s:a#b"));
}

#[tokio::test]
async fn external_upsert_creates_bumps_and_never_overwrites_a_managed_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    assert_eq!(
        upsert_external_secret_meta(&pool, "e", "k8s:a#b", "admin:root")
            .await
            .unwrap(),
        Some((true, 1))
    );
    assert_eq!(
        upsert_external_secret_meta(&pool, "e", "k8s:c#d", "admin:root")
            .await
            .unwrap(),
        Some((false, 2))
    );
    assert_eq!(
        get_secret_meta(&pool, None, "e")
            .await
            .unwrap()
            .unwrap()
            .external_ref
            .as_deref(),
        Some("k8s:c#d")
    );
    upsert_managed_secret_meta(&pool, &managed(None, "m", 3))
        .await
        .unwrap();
    assert_eq!(
        upsert_external_secret_meta(&pool, "m", "k8s:a#b", "admin:root")
            .await
            .unwrap(),
        None
    );
    let m = get_secret_meta(&pool, None, "m").await.unwrap().unwrap();
    assert_eq!((m.mode, m.version), (SecretMode::Managed, 3));
}
