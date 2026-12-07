//! The policy engine's loaders (`kubeclaw_policy::SqlPolicyEngine`, `crates/policy/src/sql.rs`): the grant rows
//! `authorize()` and `effective_grants()` compose. Each function is one statement and returns the raw row shape; the
//! policy crate maps `(verb, resource)` rows into its `PermissionSet` and owns every decision.

use sqlx::PgPool;

/// `(verb, resource)` rows of `role_permission`.
pub type GrantRow = (String, String);

/// grants(user) ∪ grants(user's groups): every permission of a role bound to the user (`subject_kind = 'user'`) or to
/// any group the user is a member of. `principal_id` is the user id as text (bound as text and cast to uuid for the
/// membership lookup). The user's status is not consulted.
pub async fn user_and_group_grants(
    pool: &PgPool,
    principal_id: &str,
) -> anyhow::Result<Vec<GrantRow>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        r#"
            WITH user_groups AS (
                SELECT group_id::text AS gid
                FROM group_member
                WHERE user_id = $1::uuid
            )
            SELECT rp.verb, rp.resource
            FROM role_permission rp
            JOIN role_binding rb ON rb.role_id = rp.role_id
            WHERE (rb.subject_kind = 'user' AND rb.subject_id = $1)
               OR (rb.subject_kind = 'group' AND rb.subject_id IN (SELECT gid FROM user_groups))
            "#,
    )
    .bind(principal_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// The `channel_manifest.verification` of the instance's type: `None` when no manifest row joins to the instance (an
/// unknown instance id).
pub async fn channel_verification(
    pool: &PgPool,
    channel_id: &str,
) -> anyhow::Result<Option<String>> {
    sqlx::query_scalar(
        r#"
            SELECT cm.verification
            FROM channel_instance ci
            JOIN channel_manifest cm ON cm.type = ci.type
            WHERE ci.id = $1
            "#,
    )
    .bind(channel_id)
    .fetch_optional(pool)
    .await
    .map_err(Into::into)
}

/// The instance's own `ceiling_role` column: outer `None` for an unknown instance, inner `None` when unset.
pub async fn channel_ceiling_role_override(
    pool: &PgPool,
    channel_id: &str,
) -> anyhow::Result<Option<Option<String>>> {
    let role: Option<Option<String>> =
        sqlx::query_scalar("SELECT ceiling_role FROM channel_instance WHERE id = $1")
            .bind(channel_id)
            .fetch_optional(pool)
            .await?;
    Ok(role)
}

/// The permissions of the role named `role`, read by name (never via `role_binding`). Empty for an unknown role.
pub async fn named_role_permissions(pool: &PgPool, role: &str) -> anyhow::Result<Vec<GrantRow>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        r#"
            SELECT rp.verb, rp.resource
            FROM role_permission rp
            JOIN role r ON r.id = rp.role_id
            WHERE r.name = $1
            "#,
    )
    .bind(role)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// ceiling(channel_instance): every permission of a role bound to the instance (`subject_kind = 'channel_instance'`).
pub async fn channel_ceiling_grants(
    pool: &PgPool,
    channel_id: &str,
) -> anyhow::Result<Vec<GrantRow>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        r#"
            SELECT rp.verb, rp.resource
            FROM role_permission rp
            JOIN role_binding rb ON rb.role_id = rp.role_id
            WHERE rb.subject_kind = 'channel_instance' AND rb.subject_id = $1
            "#,
    )
    .bind(channel_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// One (verb, resource) of a user's effective grants and where it comes from: the role that holds it and the binding's subject
/// (`user`, or a `group` the user belongs to, with the group's name). The same rows as [`user_and_group_grants`] with the provenance
/// columns, so the set of `(verb, resource)` is identical.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct GrantSource {
    pub verb: String,
    pub resource: String,
    pub role: String,
    pub subject_kind: String,
    pub group: Option<String>,
}

/// The provenance of every effective grant of `principal_id` (the user id as text), ordered for a stable report. The user's status is
/// not consulted (the nominal grants, like [`user_and_group_grants`]).
pub async fn user_and_group_grant_sources(
    pool: &PgPool,
    principal_id: &str,
) -> anyhow::Result<Vec<GrantSource>> {
    Ok(sqlx::query_as(
        r#"
            SELECT rp.verb, rp.resource, r.name AS role, rb.subject_kind, g.name AS "group"
            FROM role_permission rp
            JOIN role_binding rb ON rb.role_id = rp.role_id
            JOIN role r ON r.id = rp.role_id
            LEFT JOIN "group" g ON rb.subject_kind = 'group' AND g.id::text = rb.subject_id
            WHERE (rb.subject_kind = 'user' AND rb.subject_id = $1)
               OR (rb.subject_kind = 'group' AND rb.subject_id IN (
                    SELECT group_id::text FROM group_member WHERE user_id = $1::uuid))
            ORDER BY rp.resource, rp.verb, r.name, rb.subject_kind, g.name
            "#,
    )
    .bind(principal_id)
    .fetch_all(pool)
    .await?)
}

/// The roles bound to a channel instance as its ceiling, by name.
pub async fn channel_ceiling_roles(pool: &PgPool, channel_id: &str) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        r#"SELECT r.name FROM role r JOIN role_binding rb ON rb.role_id = r.id
           WHERE rb.subject_kind = 'channel_instance' AND rb.subject_id = $1 ORDER BY r.name"#,
    )
    .bind(channel_id)
    .fetch_all(pool)
    .await?)
}

/// One grant an ACTIVE user holds, with where it comes from, among the permissions the operator-watchers report asks about.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct HolderGrant {
    pub user_id: uuid::Uuid,
    pub username: String,
    pub integration: bool,
    pub verb: String,
    pub resource: String,
    pub role: String,
    pub subject_kind: String,
    pub group: Option<String>,
}

/// Every `read` or `admin` permission on one of `resources` held by an active user, directly or through a group, in ONE query over role
/// permissions x bindings x memberships. `resources` are the exact patterns to look for (the caller passes the resources it asks about and
/// the wildcard that covers them); the caller applies the engine's own matching. Disabled, pending and erased users are not returned.
/// Ordered by username, then for a stable report.
pub async fn holders_of(pool: &PgPool, resources: &[String]) -> anyhow::Result<Vec<HolderGrant>> {
    Ok(sqlx::query_as(
        r#"
            SELECT u.id AS user_id, u.username, u.integration, rp.verb, rp.resource,
                   r.name AS role, rb.subject_kind, g.name AS "group"
            FROM role_permission rp
            JOIN role r ON r.id = rp.role_id
            JOIN role_binding rb ON rb.role_id = rp.role_id
            LEFT JOIN "group" g ON rb.subject_kind = 'group' AND g.id::text = rb.subject_id
            JOIN "user" u ON u.status = 'active' AND (
                 (rb.subject_kind = 'user' AND rb.subject_id = u.id::text)
              OR (rb.subject_kind = 'group' AND EXISTS (
                    SELECT 1 FROM group_member gm WHERE gm.group_id::text = rb.subject_id AND gm.user_id = u.id)))
            WHERE rp.verb IN ('read', 'admin') AND rp.resource = ANY($1)
            ORDER BY u.username, u.id, rp.resource, rp.verb, r.name, rb.subject_kind, g.name
            "#,
    )
    .bind(resources)
    .fetch_all(pool)
    .await?)
}
