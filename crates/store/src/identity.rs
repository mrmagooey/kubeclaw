//! Identity reconciliation: mapping a verified external identity onto this
//! system's own principals and group memberships.

use crate::PrincipalId;
use sqlx::PgPool;

/// Source value for a membership an administrator created directly.
pub const SOURCE_LOCAL: &str = "local";

/// Source value for memberships synced from an identity provider.
pub fn oidc_source(issuer: &str) -> String {
    format!("oidc:{issuer}")
}

/// Reconciles `user`'s group memberships against the `groups` claim just
/// presented by `issuer`.
///
/// Both halves of this are load-bearing, and specifying only one is how an
/// earlier revision of this design reopened the bug it claimed to close:
///
/// - **Delete** touches only rows whose `source` matches *this* issuer. An
///   administrator's `'local'` membership is never removed by any sync, and
///   two identity providers cannot clobber each other.
/// - **Insert** is `ON CONFLICT DO NOTHING`. When a claim names a group the
///   user already holds locally, the existing row *stands, keeping its
///   `'local'` provenance*. The natural alternative --
///   `DO UPDATE SET source = excluded.source` -- silently reassigns
///   provenance to the issuer, and then the *next* reconcile, once the claim
///   drops that group, deletes an administrator's grant. First writer wins,
///   and the winner keeps its provenance.
///
/// Groups named in the claim that do not exist are created. A claim cannot
/// grant anything by itself: `group` rows carry no permissions, only
/// `role_binding` does, so an unknown group name yields an empty group until
/// an administrator binds a role to it.
pub async fn reconcile_groups(
    pool: &PgPool,
    user: PrincipalId,
    issuer: &str,
    claimed: &[String],
) -> anyhow::Result<()> {
    let source = oidc_source(issuer);
    let mut tx = pool.begin().await?;

    // Resolve claim names to group ids, creating any that do not exist yet.
    let mut claimed_ids: Vec<uuid::Uuid> = Vec::with_capacity(claimed.len());
    for name in claimed {
        let id: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO "group" (name) VALUES ($1)
               ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name
               RETURNING id"#,
        )
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;
        claimed_ids.push(id);
    }

    // Delete this issuer's stale memberships -- and only this issuer's.
    sqlx::query(
        "DELETE FROM group_member
         WHERE user_id = $1 AND source = $2 AND NOT (group_id = ANY($3))",
    )
    .bind(user.0)
    .bind(&source)
    .bind(&claimed_ids)
    .execute(&mut *tx)
    .await?;

    // Insert the claimed ones. DO NOTHING, never DO UPDATE -- see above.
    for gid in &claimed_ids {
        sqlx::query(
            "INSERT INTO group_member (group_id, user_id, source)
             VALUES ($1, $2, $3)
             ON CONFLICT (group_id, user_id) DO NOTHING",
        )
        .bind(gid)
        .bind(user.0)
        .bind(&source)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}
