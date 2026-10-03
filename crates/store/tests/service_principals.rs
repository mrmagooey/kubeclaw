use kubeclaw_store::identity::{
    self, create_service_principal, retire_service_principal, rotate_service_token_epoch,
};
use kubeclaw_store::rbac::{self, ServicePrincipalRefused};
use sqlx::PgPool;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};

async fn test_pool() -> (
    PgPool,
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
) {
    let c = Postgres::default().start().await.expect("postgres");
    let port = c.get_host_port_ipv4(5432).await.unwrap();
    let pool = PgPool::connect(&format!(
        "postgres://postgres:postgres@127.0.0.1:{port}/postgres"
    ))
    .await
    .unwrap();
    kubeclaw_store::run_migrations(&pool).await.unwrap();
    (pool, c)
}

#[test]
fn principal_names_svc_form_is_only_valid_as_a_principal_never_a_username() {
    assert!(rbac::valid_service_principal_name("svc:rag"));
    assert!(rbac::valid_service_principal_name("svc:rag_2"));
    for bad in ["svc:", "svc:Rag", "svc:a-b", "svc:a:b", "rag", "svc:rag/x"] {
        assert!(!rbac::valid_service_principal_name(bad), "{bad}");
    }
    assert!(rbac::valid_principal_name("alice") && rbac::valid_principal_name("svc:rag"));
    assert!(
        !rbac::valid_username("svc:rag"),
        "':' stays out of human usernames -- that is what makes svc: un-claimable"
    );
}

#[tokio::test]
async fn create_service_principal_is_idempotent_and_rotation_bumps_the_epoch() {
    let (pool, _c) = test_pool().await;
    let first = create_service_principal(&pool, "rag").await.unwrap();
    assert!(first.created);
    assert_eq!((first.username.as_str(), first.token_epoch), ("svc:rag", 0));
    let again = create_service_principal(&pool, "rag").await.unwrap();
    assert!(!again.created, "second call must not report created");
    assert_eq!(again.id, first.id);
    let rotated = rotate_service_token_epoch(&pool, "rag")
        .await
        .unwrap()
        .expect("exists");
    assert_eq!(rotated.token_epoch, 1);
    assert_eq!(
        rotate_service_token_epoch(&pool, "nobody").await.unwrap(),
        None,
        "positive control: unknown -> None"
    );
    assert!(
        create_service_principal(&pool, "Bad-Name").await.is_err(),
        "name must satisfy ^[a-z0-9_]+$"
    );
}

#[tokio::test]
async fn human_creation_cannot_claim_the_svc_namespace() {
    let (pool, _c) = test_pool().await;
    assert!(rbac::create_user(&pool, "svc:rag", None).await.is_err());
    assert!(
        rbac::create_user(&pool, "svcrag", None).await.is_ok(),
        "positive control"
    );
}

/// Mutation 13 (one per path): delete the kind check in `set_password`.
#[tokio::test]
async fn set_password_is_refused_for_a_service_principal_with_the_typed_error() {
    let (pool, _c) = test_pool().await;
    create_service_principal(&pool, "rag").await.unwrap();
    let err = rbac::set_password(&pool, "svc:rag", "a very long password 1")
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<ServicePrincipalRefused>().is_some(),
        "typed refusal expected, got {err:?}"
    );
    // Positive control: a human still gets a password.
    rbac::create_user(&pool, "hank", None).await.unwrap();
    assert!(rbac::set_password(&pool, "hank", "a very long password 1")
        .await
        .unwrap());
}

/// Mutation 13: delete the kind check in `link_identity`.
#[tokio::test]
async fn link_identity_is_refused_for_a_service_principal_with_the_typed_error() {
    let (pool, _c) = test_pool().await;
    create_service_principal(&pool, "rag").await.unwrap();
    let err = identity::link_identity(&pool, "channel:c1", "subj", "svc:rag")
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<ServicePrincipalRefused>().is_some(),
        "{err:?}"
    );
    rbac::create_user(&pool, "hank", None).await.unwrap();
    assert!(
        identity::link_identity(&pool, "channel:c1", "subj", "hank")
            .await
            .is_ok(),
        "positive control"
    );
}

/// Mutation 13: delete the kind check in `add_member`.
#[tokio::test]
async fn add_member_is_refused_for_a_service_principal_with_the_typed_error() {
    let (pool, _c) = test_pool().await;
    create_service_principal(&pool, "rag").await.unwrap();
    identity::create_group(&pool, "g1").await.unwrap();
    let err = identity::add_member(&pool, "g1", "svc:rag", |_| Ok(()))
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<ServicePrincipalRefused>().is_some(),
        "{err:?}"
    );
    rbac::create_user(&pool, "hank", None).await.unwrap();
    assert!(
        identity::add_member(&pool, "g1", "hank", |_| Ok(()))
            .await
            .is_ok(),
        "positive control"
    );
}

/// Mutation 13: drop the `u.kind = 'human'` join in `resolve_principal`.
/// The DB trigger normally makes such a row impossible, so the test plants it
/// with the trigger disabled (simulating a row that predates/bypasses it) to
/// prove the APPLICATION check holds on its own -- for both the channel-native
/// lookup and OIDC provisioning (which resolves through the same function).
#[tokio::test]
async fn a_planted_identity_row_for_a_service_principal_never_resolves_and_oidc_fails_closed() {
    let (pool, _c) = test_pool().await;
    let svc = create_service_principal(&pool, "rag").await.unwrap();
    sqlx::query("ALTER TABLE identity DISABLE TRIGGER identity_no_service")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ('oidc:https://idp', 'sub-1', $1)")
        .bind(svc.id).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO identity (provider, subject, user_id) VALUES ('channel:c1', 'native-1', $1)",
    )
    .bind(svc.id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        kubeclaw_store::resolve_principal(&pool, "channel:c1", "native-1")
            .await
            .unwrap(),
        None
    );
    let oidc = identity::VerifiedOidcIdentity {
        issuer: "https://idp".into(),
        subject: "sub-1".into(),
        email: None,
    };
    assert!(
        identity::resolve_or_provision_oidc(&pool, &oidc)
            .await
            .is_err(),
        "OIDC must fail closed, never resolve to the service principal"
    );
    // Positive control: a human's row resolves normally.
    let hank = match rbac::create_user(&pool, "hank", None).await.unwrap() {
        rbac::CreateUserOutcome::Created(id) => id,
        other => panic!("{other:?}"),
    };
    sqlx::query(
        "INSERT INTO identity (provider, subject, user_id) VALUES ('channel:c1', 'native-2', $1)",
    )
    .bind(hank.0)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        kubeclaw_store::resolve_principal(&pool, "channel:c1", "native-2")
            .await
            .unwrap(),
        Some(hank)
    );
}

#[tokio::test]
async fn retire_service_principal_bumps_the_epoch_and_disables() {
    let (pool, _c) = test_pool().await;
    let svc = create_service_principal(&pool, "rag").await.unwrap();
    assert!(retire_service_principal(&pool, "rag").await.unwrap());
    let (status, epoch): (String, i32) =
        sqlx::query_as(r#"SELECT status, token_epoch FROM "user" WHERE id = $1"#)
            .bind(svc.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((status.as_str(), epoch), ("disabled", 1));
    assert!(
        !retire_service_principal(&pool, "never_registered")
            .await
            .unwrap(),
        "positive control: nothing to retire -> false"
    );
}

#[tokio::test]
async fn retire_service_principal_deletes_only_its_own_role_bindings() {
    let (pool, _c) = test_pool().await;
    let svc = create_service_principal(&pool, "rag").await.unwrap();
    let other = create_service_principal(&pool, "other").await.unwrap();
    let (role,): (uuid::Uuid,) =
        sqlx::query_as("INSERT INTO role (name) VALUES ('svc-role') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    for id in [svc.id, other.id] {
        sqlx::query(
            "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
        )
        .bind(role)
        .bind(id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    }
    assert!(retire_service_principal(&pool, "rag").await.unwrap());
    let count = |id: uuid::Uuid| {
        let pool = pool.clone();
        async move {
            let (n,): (i64,) = sqlx::query_as(
                "SELECT count(*) FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1",
            )
            .bind(id.to_string())
            .fetch_one(&pool)
            .await
            .unwrap();
            n
        }
    };
    assert_eq!(
        count(svc.id).await,
        0,
        "the retired principal's bindings are gone"
    );
    assert_eq!(
        count(other.id).await,
        1,
        "positive control: another principal's binding survives"
    );
}
