// crates/store/src/seed.rs
use crate::ids::PrincipalId;
use sqlx::PgPool;

/// Creates the local admin account: a `user` row with an argon2 password
/// hash, a `('local', username)` identity link, and an `admin` role bound
/// to that user granting `admin` on `admin:*`. Fails if `username` is
/// already taken -- re-seeding never silently resets an existing admin's
/// password.
///
/// `Argon2::default()` is Argon2id with RFC 9106's low-memory recommended
/// params (19 MiB, 2 iterations, 1 lane). That is deliberately conservative
/// for a CLI that hashes one password at install time, not a high-QPS login
/// path, so there is no reason to hand-tune it down.
pub async fn seed_admin(
    pool: &PgPool,
    username: &str,
    password: &str,
) -> anyhow::Result<PrincipalId> {
    let password_hash =
        crate::rbac::hash_password(password).map_err(|e| anyhow::anyhow!("admin password: {e}"))?;

    let mut tx = pool.begin().await?;

    let user_id: uuid::Uuid = sqlx::query_scalar(
        r#"
        INSERT INTO "user" (username, status, password_hash)
        VALUES ($1, 'active', $2)
        ON CONFLICT (username) DO NOTHING
        RETURNING id
        "#,
    )
    .bind(username)
    .bind(&password_hash)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| anyhow::anyhow!("admin user '{username}' already exists"))?;

    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ('local', $1, $2)")
        .bind(username)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;

    let role_id: uuid::Uuid = sqlx::query_scalar(
        r#"
        INSERT INTO role (name) VALUES ('admin')
        ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name
        RETURNING id
        "#,
    )
    .fetch_one(&mut *tx)
    .await?;

    sqlx::query(
        r#"
        INSERT INTO role_permission (role_id, verb, resource)
        VALUES ($1, 'admin', 'admin:*')
        ON CONFLICT (role_id, verb, resource) DO NOTHING
        "#,
    )
    .bind(role_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(user_id.to_string())
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(PrincipalId(user_id))
}
