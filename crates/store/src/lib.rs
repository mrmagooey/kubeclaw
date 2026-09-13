mod ids;
mod seed;

pub mod conversation;
pub mod schedule;

pub use ids::{ChannelInstanceId, PrincipalId};
pub use seed::seed_admin;

use sqlx::PgPool;

/// Applies every pending migration under `crates/store/migrations/`, in
/// filename order. Safe to call on every startup: sqlx tracks applied
/// migrations in its own `_sqlx_migrations` table, so this is a no-op once
/// the schema is current.
pub async fn run_migrations(pool: &PgPool) -> anyhow::Result<()> {
    sqlx::migrate!("./migrations").run(pool).await?;
    Ok(())
}

/// Looks up the principal linked to a channel-native or OIDC identity.
/// Returns `None` for an identity nobody has linked yet. The caller (the
/// coordinator, in M2) is responsible for falling back to the built-in
/// `anonymous` principal per spec §4.2 -- this function only reports what
/// the `identity` table actually holds.
pub async fn resolve_principal(
    pool: &PgPool,
    provider: &str,
    subject: &str,
) -> anyhow::Result<Option<PrincipalId>> {
    let row: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT user_id FROM identity WHERE provider = $1 AND subject = $2")
            .bind(provider)
            .bind(subject)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(PrincipalId))
}
