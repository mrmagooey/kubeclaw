// crates/store/src/seed.rs
use crate::ids::PrincipalId;
use sqlx::PgPool;

/// `seed_admin` found `username` already taken. A typed error (carried inside
/// the returned `anyhow::Error`; recover it with `downcast_ref`) so the CLI can
/// give it its own exit code and `--if-missing` can treat it as success.
#[derive(Debug)]
pub struct AdminAlreadyExists(pub String);

impl std::fmt::Display for AdminAlreadyExists {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "admin user '{}' already exists; not changed", self.0)
    }
}

impl std::error::Error for AdminAlreadyExists {}

/// `seed --if-missing` found `username` already taken by a user that is not a working admin: it is disabled, or it does not hold
/// the admin grant through a DIRECT role binding (a group binding is not looked at: `admin` on `admin:*` can never be granted to a
/// group, so a group cannot make an admin). "Already exists" would otherwise report an admin account that cannot administer.
#[derive(Debug)]
pub struct ExistingUserNotAdmin(pub String, pub &'static str);

impl std::fmt::Display for ExistingUserNotAdmin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "user '{}' already exists but {}; choose another admin username, or enable the user / bind the admin role to it directly (a group binding does not count)",
            self.0, self.1
        )
    }
}

impl std::error::Error for ExistingUserNotAdmin {}

/// What [`verify_existing_admin`] found about an acceptable existing admin.
#[derive(Debug, PartialEq, Eq)]
pub struct ExistingAdmin {
    /// False when the user has no local password hash (it can only sign in through another identity).
    pub has_password: bool,
}

/// Checks that the existing user `username` is `active` and holds the grant `seed_admin` gives (`admin` on `admin:*`, through a
/// role bound DIRECTLY to the user). Used by `seed --if-missing` before it treats [`AdminAlreadyExists`] as success.
pub async fn verify_existing_admin(pool: &PgPool, username: &str) -> anyhow::Result<ExistingAdmin> {
    let row: Option<(String, bool, i64)> = sqlx::query_as(
        r#"
        SELECT u.status, u.password_hash IS NOT NULL,
               (SELECT count(*) FROM role_binding rb
                  JOIN role_permission rp ON rp.role_id = rb.role_id
                 WHERE rb.subject_kind = 'user' AND rb.subject_id = u.id::text
                   AND rp.verb = 'admin' AND rp.resource = 'admin:*')
        FROM "user" u WHERE u.username = $1
        "#,
    )
    .bind(username)
    .fetch_optional(pool)
    .await?;
    let Some((status, has_password, grants)) = row else {
        return Err(ExistingUserNotAdmin(username.to_string(), "has vanished").into());
    };
    if status != "active" {
        return Err(ExistingUserNotAdmin(username.to_string(), "is disabled").into());
    }
    if grants == 0 {
        return Err(ExistingUserNotAdmin(
            username.to_string(),
            "does not hold the admin role (admin on admin:*) through a direct binding",
        )
        .into());
    }
    Ok(ExistingAdmin { has_password })
}

/// Creates the local admin account: a `user` row with an argon2 password
/// hash, a `('local', username)` identity link, and an `admin` role bound
/// to that user granting `admin` on `admin:*`. Fails with
/// [`AdminAlreadyExists`] if `username` is already taken -- re-seeding never
/// silently resets an existing admin's password.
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
    .ok_or_else(|| AdminAlreadyExists(username.to_string()))?;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_already_exists_names_the_user_and_is_recoverable_from_anyhow() {
        let e: anyhow::Error = AdminAlreadyExists("root".into()).into();
        assert_eq!(
            e.to_string(),
            "admin user 'root' already exists; not changed"
        );
        assert!(e.downcast_ref::<AdminAlreadyExists>().is_some());
    }
}
