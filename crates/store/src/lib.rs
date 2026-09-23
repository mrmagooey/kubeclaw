mod ids;
mod seed;
mod text;

pub mod capability;
pub mod conversation;
pub mod identity;
pub mod schedule;

pub use ids::{ChannelInstanceId, PrincipalId};
pub use seed::seed_admin;

use sqlx::PgPool;

/// The built-in anonymous principal (architecture §4.2). A real `user` row,
/// so conversations and audit rows keep their foreign keys; zero grants, so
/// "a conversation and zero tools" falls out of ceiling RBAC with no special
/// case in the turn loop. Seeded idempotently by
/// `migrations/0010_anonymous_principal.sql`.
pub const ANONYMOUS_PRINCIPAL: uuid::Uuid = uuid::uuid!("00000000-0000-0000-0000-000000000001");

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
/// coordinator) is responsible for falling back to `ANONYMOUS_PRINCIPAL`
/// per spec §4.2 -- this function only reports what the `identity` table
/// actually holds; it never returns `ANONYMOUS_PRINCIPAL` itself.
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

/// Whether this channel instance's manifest demands verified end-user
/// identity (`channel_manifest.verified_identity`, joined through
/// `channel_instance.type`).
///
/// Returns `false` when the instance has no row at all: an instance that
/// does not exist cannot demand verification, and the caller's own
/// identity lookup will fail for it moments later anyway. Note this is
/// NOT a fail-open default for a *known* channel -- the column is
/// `NOT NULL`, so a real instance always yields its manifest's real value.
pub async fn channel_requires_verified_identity(
    pool: &PgPool,
    channel_instance_id: &str,
) -> anyhow::Result<bool> {
    let row: Option<bool> = sqlx::query_scalar(
        "SELECT m.verified_identity \
         FROM channel_instance i JOIN channel_manifest m ON m.type = i.type \
         WHERE i.id = $1",
    )
    .bind(channel_instance_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.unwrap_or(false))
}
