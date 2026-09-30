use crate::{
    engine::Decision, engine::PolicyEngine, AuthzRequest, Grant, PermissionSet, ResourceRef, Verb,
};
use sqlx::PgPool;

pub struct SqlPolicyEngine {
    pool: PgPool,
}

impl SqlPolicyEngine {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn verb_to_str(v: Verb) -> &'static str {
    match v {
        Verb::Invoke => "invoke",
        Verb::Read => "read",
        Verb::Admin => "admin",
    }
}

fn verb_from_str(s: &str) -> anyhow::Result<Verb> {
    match s {
        "invoke" => Ok(Verb::Invoke),
        "read" => Ok(Verb::Read),
        "admin" => Ok(Verb::Admin),
        other => anyhow::bail!("unknown verb {other:?} in role_permission row"),
    }
}

fn rows_to_permission_set(rows: Vec<(String, String)>) -> anyhow::Result<PermissionSet> {
    let mut grants = Vec::with_capacity(rows.len());
    for (verb, resource) in rows {
        grants.push(Grant {
            verb: verb_from_str(&verb)?,
            resource: ResourceRef(resource),
        });
    }
    Ok(PermissionSet(grants))
}

impl SqlPolicyEngine {
    /// grants(user) ∪ grants(user's groups) — the union half of §4.2's
    /// composition rule. Done here, in SQL plus one pure merge, because it
    /// requires the database; `PermissionSet::effective` (Task 7) only
    /// receives the already-unioned result.
    async fn load_user_and_group_grants(
        &self,
        principal_id: &str,
    ) -> anyhow::Result<PermissionSet> {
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
        .fetch_all(&self.pool)
        .await?;
        rows_to_permission_set(rows)
    }

    /// ceiling(channel_instance) — the right-hand side of §4.2's
    /// composition rule. A channel instance with no role_binding rows at
    /// all yields an empty (not `None`) PermissionSet: it ceilings every
    /// principal down to nothing, which is the correct behavior for a
    /// channel nobody has configured any grants for.
    async fn load_channel_ceiling(&self, channel_id: &str) -> anyhow::Result<PermissionSet> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            r#"
            SELECT rp.verb, rp.resource
            FROM role_permission rp
            JOIN role_binding rb ON rb.role_id = rp.role_id
            WHERE rb.subject_kind = 'channel_instance' AND rb.subject_id = $1
            "#,
        )
        .bind(channel_id)
        .fetch_all(&self.pool)
        .await?;
        rows_to_permission_set(rows)
    }

    /// Every decision, allow or deny, gets exactly one audit row (spec
    /// §4.3). `turn_id` is left NULL: `AuthzRequest` has no turn context to
    /// give it yet in this milestone.
    ///
    /// NOTE ON SCHEMA MISMATCH: the task brief's sample code for this
    /// function inserted into a column named `principal_id` and bound
    /// `reason` as `Option<&str>` (NULL on allow). Neither matches the real,
    /// already-committed schema in
    /// crates/store/migrations/0004_audit_quota.sql: the column is named
    /// `principal` (not `principal_id`), and `reason TEXT NOT NULL` has no
    /// NULL case at all -- every row, allow or deny, must carry a non-empty
    /// human-readable reason. This function has been written against the
    /// real migration, not the brief's sample, per the standing instruction
    /// that a real constraint outranks a fixture/sample when they disagree.
    async fn write_audit(
        &self,
        principal_id: &str,
        verb: Verb,
        resource: &str,
        verdict: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        sqlx::query(
            r#"
            INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at)
            VALUES ($1::uuid, $2, $3, $4, $5, now())
            "#,
        )
        .bind(principal_id)
        .bind(verb_to_str(verb))
        .bind(resource)
        .bind(verdict)
        .bind(reason)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl PolicyEngine for SqlPolicyEngine {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
        let principal_id = req.principal.0.to_string();
        let resource = req.resource.0.as_str();

        // S3-T4: a disabled (or deleted) principal is denied unconditionally,
        // before any grant is even loaded -- this is the one chokepoint
        // every tool invocation, capability, hook, admin route
        // (`require_admin_grant`), and channel-access check already funnels
        // through, so gating it here covers all of them with no per-caller
        // change. Deliberately NOT implemented by zeroing `effective_grants`
        // for a disabled principal (its own doc comment above explains why:
        // the admin surface's escalation guards -- set-password, the
        // disable/enable routes themselves, role/binding/group routes --
        // call `effective_grants` directly to reason about a target's
        // NOMINAL permission set regardless of whether they are currently
        // active. Zeroing it here would make every one of those guards
        // trivially pass against a disabled target, which is exactly
        // backwards for `/admin/users/:username/enable`: a narrow admin
        // re-enabling a disabled superadmin must still fail dominance.
        let active: Option<bool> =
            sqlx::query_scalar(r#"SELECT status = 'active' FROM "user" WHERE id = $1::uuid"#)
                .bind(&principal_id)
                .fetch_optional(&self.pool)
                .await?;
        if active != Some(true) {
            let reason = "principal is disabled or does not exist".to_string();
            self.write_audit(&principal_id, req.verb, resource, "deny", &reason)
                .await?;
            return Ok(Decision::Deny { reason });
        }

        let user_grants = self.effective_grants(req.principal).await?;

        let ceiling = match &req.channel {
            Some(channel) => Some(self.load_channel_ceiling(&channel.0).await?),
            None => None,
        };

        let effective = PermissionSet::effective(&user_grants, ceiling.as_ref());
        let decision = if effective.allows(req.verb, resource) {
            Decision::Allow
        } else if !user_grants.allows(req.verb, resource) {
            Decision::Deny {
                reason: format!("principal has no grant for {:?} on {resource}", req.verb),
            }
        } else {
            Decision::Deny {
                reason: format!(
                    "channel ceiling does not permit {:?} on {resource}",
                    req.verb
                ),
            }
        };

        let (verdict, reason) = match &decision {
            Decision::Allow => (
                "allow",
                format!(
                    "principal has an effective grant for {:?} on {resource}",
                    req.verb
                ),
            ),
            Decision::Deny { reason } => ("deny", reason.clone()),
        };
        self.write_audit(&principal_id, req.verb, resource, verdict, &reason)
            .await?;

        Ok(decision)
    }

    /// No audit row: this is a read used by administration guards (A9/A10),
    /// not an authorization decision (`authorize` is the only call site
    /// that writes `authz_audit`).
    ///
    /// (S3-T4) Deliberately NOT filtered by `"user".status`: it reports the
    /// principal's NOMINAL grants (what they hold via `role_binding`,
    /// active or not), which is what a dominance guard needs to reason
    /// about -- including `/admin/users/:username/enable`'s own guard,
    /// which by definition runs against a currently-disabled target.
    /// `authorize` (above) is the one place `"user".status` is enforced.
    async fn effective_grants(
        &self,
        principal: kubeclaw_store::PrincipalId,
    ) -> anyhow::Result<PermissionSet> {
        self.load_user_and_group_grants(&principal.0.to_string())
            .await
    }
}
