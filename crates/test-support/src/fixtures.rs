//! Row-level fixtures shared by the principal-claims tests (one copy, not one per test file).
use sqlx::PgPool;
use uuid::Uuid;

pub async fn insert_user(pool: &PgPool, username: &str, email: Option<&str>, status: &str) -> Uuid {
    sqlx::query_scalar(
        r#"INSERT INTO "user" (username, email, status) VALUES ($1, $2, $3) RETURNING id"#,
    )
    .bind(username)
    .bind(email)
    .bind(status)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// One membership; first writer wins on `(group, user)`, like `reconcile_groups`.
pub async fn add_member(pool: &PgPool, user: Uuid, group: &str, source: &str) {
    let gid: Uuid = sqlx::query_scalar(
          r#"INSERT INTO "group" (name) VALUES ($1) ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name RETURNING id"#,
      ).bind(group).fetch_one(pool).await.unwrap();
    sqlx::query("INSERT INTO group_member (group_id, user_id, source) VALUES ($1, $2, $3) ON CONFLICT (group_id, user_id) DO NOTHING")
          .bind(gid).bind(user).bind(source).execute(pool).await.unwrap();
}

/// A channel manifest of type `<id>-type` with the given `verification`, and an instance `<id>`.
/// `signed_webhook` gets an empty `verification_config` (the CHECK requires one; only the
/// verification string is read by the claims tests).
pub async fn insert_channel(pool: &PgPool, id: &str, verification: &str) {
    let ty = format!("{id}-type");
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features, verification_config) VALUES ($1, $2, 'brokered', $3, '{}'::jsonb, CASE WHEN $3 = 'signed_webhook' THEN '{}'::jsonb END)")
          .bind(&ty).bind(format!("registry.example/c@sha256:{}", "0".repeat(64))).bind(verification).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, NULL)")
          .bind(id).bind(&ty).execute(pool).await.unwrap();
}

/// `invoke <resource>` granted to `subject` through a fresh single-permission role.
pub async fn grant_role(pool: &PgPool, subject_kind: &str, subject_id: &str, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("r-{role_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)")
        .bind(role_id)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(subject_kind)
        .bind(subject_id)
        .execute(pool)
        .await
        .unwrap();
}

/// The documented operator fix for an unverified channel: widen the global `unverified-ceiling` role.
pub async fn widen_unverified_ceiling(pool: &PgPool, resource: &str) {
    let role: Uuid = sqlx::query_scalar("SELECT id FROM role WHERE name = 'unverified-ceiling'")
        .fetch_one(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) SELECT $1, 'invoke', $2 WHERE NOT EXISTS (SELECT 1 FROM role_permission WHERE role_id = $1 AND resource = $2)")
          .bind(role).bind(resource).execute(pool).await.unwrap();
}
