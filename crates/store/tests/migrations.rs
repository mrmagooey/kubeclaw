use kubeclaw_store::run_migrations;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::ContainerAsync;

async fn test_pool() -> (PgPool, ContainerAsync<Postgres>) {
    let container = Postgres::default()
        .start()
        .await
        .expect("start postgres container");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("get mapped port");
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .expect("connect to postgres");
    run_migrations(&pool).await.expect("run migrations");
    (pool, container)
}

#[tokio::test]
async fn migrations_apply_and_identity_constraints_hold() {
    let (pool, _container) = test_pool().await;

    // duplicate username is rejected
    sqlx::query(r#"INSERT INTO "user" (username, status) VALUES ('alice', 'active')"#)
        .execute(&pool)
        .await
        .expect("insert first alice");
    let dup = sqlx::query(r#"INSERT INTO "user" (username, status) VALUES ('alice', 'active')"#)
        .execute(&pool)
        .await;
    assert!(
        dup.is_err(),
        "duplicate username must violate the unique constraint"
    );

    // identity's composite PK rejects a duplicate (provider, subject) pair
    let user_id: uuid::Uuid =
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'alice'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO identity (provider, subject, user_id) VALUES ('oidc:okta', 'sub-1', $1)",
    )
    .bind(user_id)
    .execute(&pool)
    .await
    .expect("insert first identity link");
    let dup_identity = sqlx::query(
        "INSERT INTO identity (provider, subject, user_id) VALUES ('oidc:okta', 'sub-1', $1)",
    )
    .bind(user_id)
    .execute(&pool)
    .await;
    assert!(
        dup_identity.is_err(),
        "duplicate (provider, subject) must violate the composite PK"
    );

    // group_member cascades when the user is deleted
    let group_id: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "group" (name) VALUES ('ops') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO group_member (group_id, user_id) VALUES ($1, $2)")
        .bind(group_id)
        .bind(user_id)
        .execute(&pool)
        .await
        .expect("insert group member");
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(user_id)
        .execute(&pool)
        .await
        .expect("delete user");
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM group_member WHERE group_id = $1")
            .bind(group_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        remaining, 0,
        "group_member row must cascade-delete with its user"
    );
}

#[tokio::test]
async fn rbac_allow_only_constraints_hold() {
    let (pool, _container) = test_pool().await;

    let role_id: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO role (name) VALUES ('operator') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();

    // a valid grant is accepted
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'tool:web_search')",
    )
    .bind(role_id)
    .execute(&pool)
    .await
    .expect("insert valid permission");

    // there is no 'deny' verb and no effect/polarity column -- RBAC here is
    // allow-only by construction, not by convention
    let bad_verb = sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'deny', 'tool:web_search')",
    )
    .bind(role_id)
    .execute(&pool)
    .await;
    assert!(
        bad_verb.is_err(),
        "'deny' is not a valid verb; there is no deny primitive"
    );

    // role_binding.subject_kind is restricted to user | group | channel_instance
    let bad_binding = sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'robot', 'x')",
    )
    .bind(role_id)
    .execute(&pool)
    .await;
    assert!(
        bad_binding.is_err(),
        "subject_kind must be one of user | group | channel_instance"
    );

    // a channel_instance binding is how a channel's ceiling (spec §4.2) is expressed
    let good_binding = sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'channel_instance', 'slack-prod')",
    )
    .bind(role_id)
    .execute(&pool)
    .await;
    assert!(
        good_binding.is_ok(),
        "a channel_instance ceiling binding must be accepted"
    );
}

#[tokio::test]
async fn role_permission_has_no_effect_column() {
    let (pool, _container) = test_pool().await;
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns WHERE table_name = 'role_permission'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(
        !columns
            .iter()
            .any(|c| c == "effect" || c == "polarity" || c == "deny"),
        "role_permission must stay allow-only; no deny/effect/polarity column: {columns:?}"
    );
}
