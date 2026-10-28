// crates/store/tests/registration_policy.rs
use kubeclaw_store::registration_policy::{
    get, put, RegistrationMode, RegistrationPolicy, DEFAULT_PENDING_MAX,
};
use kubeclaw_test_support::fixtures::insert_user;
use sqlx::PgPool;
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

#[tokio::test]
async fn migration_0056_seeds_an_open_policy_widens_status_and_does_not_backfill_created_at() {
    let (pool, _g) = test_pool().await;

    // Seed row: open, no gate, 1000.
    let rec = get(&pool).await.expect("the seeded policy row must exist");
    assert_eq!(
        rec.policy,
        RegistrationPolicy {
            mode: RegistrationMode::Open,
            allowed_groups: vec![],
            allowed_email_domains: vec![],
            pending_max: DEFAULT_PENDING_MAX,
        }
    );
    assert_eq!(rec.updated_by, None);

    // The status CHECK now admits 'pending' and still refuses anything else.
    let pending = insert_user(&pool, "p1", None, "pending").await;
    let status: String = sqlx::query_scalar(r#"SELECT status FROM "user" WHERE id = $1"#)
        .bind(pending)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "pending");
    let bogus = sqlx::query(r#"INSERT INTO "user" (username, status) VALUES ('bogus', 'bogus')"#)
        .execute(&pool)
        .await;
    let code = match bogus {
        Err(sqlx::Error::Database(e)) => e.code().map(|c| c.to_string()),
        other => panic!("a bogus status must violate the CHECK, got {other:?}"),
    };
    assert_eq!(code.as_deref(), Some("23514"), "check_violation");

    // Exactly ONE check constraint on "user" mentions 'pending' (the old one was dropped, not left beside it).
    let n: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM pg_constraint
           WHERE conrelid = '"user"'::regclass AND contype = 'c'
             AND pg_get_constraintdef(oid) LIKE '%status%'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 1, "exactly one status CHECK must remain");

    // No backfill: the seeded anonymous principal pre-dates the column, so its created_at is NULL ...
    let anon_created: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar(r#"SELECT created_at FROM "user" WHERE id = $1"#)
            .bind(kubeclaw_store::ANONYMOUS_PRINCIPAL)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(anon_created, None);
    // ... while a row inserted now gets the time (positive control for the NULL assertion above).
    let created: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar(r#"SELECT created_at FROM "user" WHERE id = $1"#)
            .bind(pending)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(created.is_some());
}

#[tokio::test]
async fn the_policy_table_is_a_single_validated_row() {
    let (pool, _g) = test_pool().await;
    for sql in [
        "INSERT INTO registration_policy (id, mode, pending_max) VALUES (2, 'open', 10)",
        "UPDATE registration_policy SET mode = 'Closed' WHERE id = 1",
        "UPDATE registration_policy SET pending_max = 0 WHERE id = 1",
        "UPDATE registration_policy SET pending_max = 100001 WHERE id = 1",
    ] {
        let r = sqlx::query(sql).execute(&pool).await;
        let code = match r {
            Err(sqlx::Error::Database(e)) => e.code().map(|c| c.to_string()),
            other => panic!("must be refused: {sql}: {other:?}"),
        };
        assert_eq!(code.as_deref(), Some("23514"), "check_violation: {sql}");
    }
    // Positive control: a valid update to the same row succeeds, so the refusals above came from the CHECKs.
    sqlx::query("UPDATE registration_policy SET pending_max = 5 WHERE id = 1")
        .execute(&pool)
        .await
        .expect("a valid update must succeed");
    assert_eq!(get(&pool).await.unwrap().policy.pending_max, 5);
}

#[tokio::test]
async fn put_replaces_the_document_stamps_the_actor_and_audits_it() {
    let (pool, _g) = test_pool().await;
    let actor = Uuid::new_v4();
    let policy = RegistrationPolicy {
        mode: RegistrationMode::Approval,
        allowed_groups: vec!["staff".into(), "ops".into()],
        allowed_email_domains: vec!["corp.example".into()],
        pending_max: 25,
    };
    let rec = put(&pool, &policy, actor).await.unwrap();
    assert_eq!(rec.policy, policy);
    assert_eq!(rec.updated_by, Some(actor));
    assert_eq!(get(&pool).await.unwrap().policy, policy);

    let rows: Vec<(Option<Uuid>, String, String, String, String)> = sqlx::query_as(
        "SELECT principal, verb, resource, verdict, reason FROM authz_audit WHERE resource = 'admin:registration'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, Some(actor));
    assert_eq!(rows[0].1, "admin");
    assert_eq!(rows[0].3, "allow");
    assert_eq!(rows[0].4, "mode=approval;groups=staff,ops;domains=corp.example;pending_max=25");
}

#[tokio::test]
async fn a_missing_policy_row_is_an_error_not_an_implicit_open() {
    let (pool, _g) = test_pool().await;
    sqlx::query("DELETE FROM registration_policy").execute(&pool).await.unwrap();
    assert!(get(&pool).await.is_err(), "no row must fail closed");
    let put_err = put(
        &pool,
        &RegistrationPolicy {
            mode: RegistrationMode::Open,
            allowed_groups: vec![],
            allowed_email_domains: vec![],
            pending_max: 10,
        },
        Uuid::new_v4(),
    )
    .await;
    assert!(put_err.is_err(), "put must not resurrect a deleted row silently");
}
