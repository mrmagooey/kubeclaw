//! Test-fixture support used by the `kubeclaw-coordinator seed-e2e-fixture` subcommand (env-gated by
//! `KUBECLAW_ALLOW_SEED_FIXTURE=1`): the one transaction that seeds a channel instance, its principal and the tools,
//! capabilities and grants an e2e or integration test asks for. Not a production API: nothing outside that subcommand
//! and its tests may call it.

use anyhow::Context;
use sqlx::PgPool;
use uuid::Uuid;

/// One `--register-tool` row, with every per-tool flag already resolved by the subcommand.
#[derive(Debug, Clone)]
pub struct FixtureTool {
    pub name: String,
    pub image: String,
    /// The `credentials` column: zero or one credential id.
    pub credentials: Vec<String>,
    /// The `resources` JSON text (`{}` unless `--register-tool-resources` names this tool).
    pub resources_json: String,
    pub needs_workspace: bool,
    pub uses: serde_json::Value,
    pub identity_claims: Option<serde_json::Value>,
    pub background_deadline_seconds: Option<i32>,
}

/// One `--register-capability` row, with every per-capability flag already resolved by the subcommand.
#[derive(Debug, Clone)]
pub struct FixtureCapability {
    pub name: String,
    pub endpoint: String,
    pub hooks: Vec<String>,
    pub uses: serde_json::Value,
    pub identity_claims: Option<serde_json::Value>,
    pub approval_tools: serde_json::Value,
}

/// Everything `seed_e2e_fixture` writes.
#[derive(Debug, Clone)]
pub struct SeedFixture<'a> {
    pub channel_instance_id: &'a str,
    pub channel_type: &'a str,
    pub principal_username: &'a str,
    /// The channel instance's bearer credential; stored hashed (`registry::hash_credential`).
    pub credential: &'a str,
    /// An explicit `--verification` was given: an existing `channel_manifest` row's scheme is rewritten.
    pub rewrite_verification: bool,
    /// The manifest's `verification` (`none` unless given).
    pub verification: &'a str,
    /// The trust cap role every grant also widens (`unverified-ceiling` or `attested-ceiling`).
    pub ceiling_role: &'a str,
    pub tools: Vec<FixtureTool>,
    /// Resources granted after the tool rows and before the capability rows (`tool:<name>` for every
    /// `--grant-tool`, then `credential:<id>` for every granted tool's credential).
    pub tool_grants: Vec<String>,
    pub capabilities: Vec<FixtureCapability>,
    /// Raw `--grant` resources, granted after the capability rows.
    pub grants: Vec<String>,
}

/// Native identity is fixed, not a CLI argument: `resolve_principal` (crates/store/src/lib.rs) looks up
/// ('channel:<instance_id>', native_identity), and every test-fixture channel instance created by this command carries
/// exactly one linked identity, so there is nothing for a second, differently-named identity to disambiguate.
/// e2e/tests/support::seed_e2e_fixture and turn.rs's POST bodies both hardcode the matching "user": "e2e-user" for this
/// same reason.
pub const FIXED_NATIVE_IDENTITY: &str = "e2e-user";

/// Runs the whole seed in one transaction and returns the new user's id.
pub async fn seed_e2e_fixture(pool: &PgPool, f: &SeedFixture<'_>) -> anyhow::Result<Uuid> {
    let mut tx = pool
        .begin()
        .await
        .context("beginning seed-e2e-fixture transaction")?;

    // Idempotent re-seed: this command is re-run against the same database
    // by every e2e suite invocation (not just once against a fresh one), so
    // a prior run's rows for this exact channel_instance_id/
    // principal_username must be torn down first, or the channel_instance
    // insert below hits its primary key. Scoped narrowly to what THIS
    // fixture created:
    //   - `role` rows via their `role_binding` to this channel_instance
    //     (every role `grant_resource` creates is bound to both the
    //     channel_instance and the user, per its own doc comment), which
    //     cascades their `role_permission` and `role_binding` rows too.
    //   - the `user` row, which cascades its `identity` row.
    //   - the `channel_instance` row itself -- nothing holds a real FK to
    //     it any more (migration 0008 dropped schedule's), so this is safe
    //     on its own.
    // `tool_manifest` rows are left to their existing `ON CONFLICT DO
    // NOTHING` below: this fixture never changes a tool's definition
    // between runs, so there is nothing to reconcile there.
    sqlx::query(
        "DELETE FROM role WHERE id IN ( \
             SELECT role_id FROM role_binding \
             WHERE subject_kind = 'channel_instance' AND subject_id = $1 \
         )",
    )
    .bind(f.channel_instance_id)
    .execute(&mut *tx)
    .await
    .context("clearing prior e2e-fixture roles for this channel_instance")?;

    sqlx::query(r#"DELETE FROM "user" WHERE username = $1"#)
        .bind(f.principal_username)
        .execute(&mut *tx)
        .await
        .context("clearing prior e2e-fixture user")?;

    sqlx::query("DELETE FROM channel_instance WHERE id = $1")
        .bind(f.channel_instance_id)
        .execute(&mut *tx)
        .await
        .context("clearing prior e2e-fixture channel_instance")?;

    // Ruling 9: only an explicit --verification rewrites an existing manifest's scheme (the web/matrix/signed e2e seeds rely on
    // a pre-existing manifest being left alone).
    let manifest_sql = if f.rewrite_verification {
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ($1, $2, 'brokered', $4, '{}'::jsonb, $3) \
         ON CONFLICT (type) DO UPDATE SET verification = EXCLUDED.verification"
    } else {
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ($1, $2, 'brokered', $4, '{}'::jsonb, $3) \
         ON CONFLICT (type) DO NOTHING"
    };
    sqlx::query(manifest_sql)
        .bind(f.channel_type)
        .bind(format!(
            "registry.example/kubeclaw-channel-{}@sha256:{}",
            f.channel_type,
            "0".repeat(64)
        ))
        // ponytail: empty, per task-1's controller ruling -- later tasks decide
        // the e2e-fixture allowed_entries contents.
        .bind(Vec::<String>::new())
        .bind(f.verification)
        .execute(&mut *tx)
        .await
        .context("inserting channel_manifest")?;

    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ($1, $2, '{}'::jsonb, $3)",
    )
    .bind(f.channel_instance_id)
    .bind(f.channel_type)
    .bind(crate::registry::hash_credential(f.credential))
    .execute(&mut *tx)
    .await
    .with_context(|| {
        format!(
            "inserting channel_instance '{}' -- does it already exist?",
            f.channel_instance_id
        )
    })?;

    let user_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ($1, 'active') RETURNING id"#,
    )
    .bind(f.principal_username)
    .fetch_one(&mut *tx)
    .await
    .with_context(|| {
        format!(
            "inserting user '{}' -- does it already exist?",
            f.principal_username
        )
    })?;

    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{}", f.channel_instance_id))
        .bind(FIXED_NATIVE_IDENTITY)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .context("inserting identity")?;

    for tool in &f.tools {
        // `needs_workspace` is bound explicitly on every seed, in BOTH directions, via `ON CONFLICT ... DO UPDATE`
        // rather than a one-directional follow-up `UPDATE` after an `ON CONFLICT DO NOTHING` insert, so every seed
        // call's own `needs_workspace` is the ground truth for that name (docs/specs/2026-09-30-v2-tool-attachments.md,
        // task-5 fix round 1, finding 3).
        // GATE8 fix-round review: also refresh `credentials` on conflict (mirroring the `capability_manifest` upsert
        // below), so a row poisoned by a pre-fix seed run self-heals when the command re-seeds the same tool name.
        // the seed never declares reporting (a test sets it directly); resetting it on conflict keeps a re-seed valid after a
        // killed run (P18)
        sqlx::query(
            "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, uses, identity_claims, background_deadline_seconds) \
             VALUES ($1, $2, $3, '{}'::jsonb, $4, $5::jsonb, 30, $6, $7, $8, $9) \
             ON CONFLICT (name) DO UPDATE SET needs_workspace = EXCLUDED.needs_workspace, \
             credentials = EXCLUDED.credentials, uses = EXCLUDED.uses, \
             identity_claims = EXCLUDED.identity_claims, \
             background_deadline_seconds = EXCLUDED.background_deadline_seconds, \
             background_reporting = false",
        )
        .bind(&tool.name)
        .bind(&tool.image)
        .bind(format!("e2e fixture tool {}", tool.name))
        .bind(&tool.credentials)
        .bind(tool.resources_json.as_str())
        .bind(tool.needs_workspace)
        // TEST-ONLY `--tool-uses` (F19): applied on conflict too.
        .bind(&tool.uses)
        // TEST-ONLY --tool-identity-claims: applied on conflict too, so omitting the flag
        // CLEARS a previous run's declaration.
        .bind(&tool.identity_claims)
        // TEST-ONLY --tool-background (G5c): applied on conflict too; omitted = NULL (foreground).
        .bind(tool.background_deadline_seconds)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("inserting tool_manifest '{}'", tool.name))?;
    }

    for resource in &f.tool_grants {
        grant_resource(
            &mut tx,
            f.channel_instance_id,
            user_id,
            resource,
            f.ceiling_role,
        )
        .await?;
    }

    // `capability_manifest` rows (Task 8). `image` needs no real digest --
    // the turn loop's visible-tool-list step only reads `name`, `endpoint`
    // and `hooks` (crates/store/src/capability.rs) -- but the table's own
    // CHECK constraint (0003_registry.sql) still requires a well-formed
    // `@sha256:` reference, so a synthetic one satisfies it exactly the way
    // the channel_manifest insert above already does for `image`.
    // `ON CONFLICT ... DO UPDATE`, not `DO NOTHING`: unlike a registered
    // tool's definition, a re-seeded capability's endpoint/hooks are
    // exactly what THIS run's fixture wants to be true, and a prior run's
    // stale hooks list must not silently linger. The same goes for a prior
    // run's `hook_config` (#122 #123), which this flag cannot express: reset.
    for cap in &f.capabilities {
        // The env-gated (`KUBECLAW_ALLOW_SEED_FIXTURE=1`), TEST-ONLY, operator-trusted writer of `capability_manifest`: it is exempt from
        // the `admin:roles` check that guards every admin write path to a mandatory (`scope: "all"`) hook, and its `ON CONFLICT` resets
        // `hook_config` (so it can clear an `all` scope). docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.3.
        sqlx::query(
            "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses, identity_claims, approval_tools) \
             VALUES ($1, $2, $3, '{}'::text[], $4, $5, $6, $7) \
             ON CONFLICT (name) DO UPDATE SET endpoint = EXCLUDED.endpoint, hooks = EXCLUDED.hooks, \
             uses = EXCLUDED.uses, identity_claims = EXCLUDED.identity_claims, approval_tools = EXCLUDED.approval_tools, hook_config = '{}'::jsonb",
        )
        .bind(&cap.name)
        .bind(format!(
            "registry.example/kubeclaw-capability-{}@sha256:{}",
            cap.name,
            "0".repeat(64)
        ))
        .bind(&cap.endpoint)
        .bind(&cap.hooks)
        // TEST-ONLY `--capability-uses`: applied on conflict too.
        .bind(&cap.uses)
        // TEST-ONLY `--capability-identity-claims`: applied on conflict too.
        .bind(&cap.identity_claims)
        // TEST-ONLY `--capability-approval-tools`: applied on conflict too.
        .bind(&cap.approval_tools)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("inserting capability_manifest '{}'", cap.name))?;
    }

    for resource in &f.grants {
        grant_resource(
            &mut tx,
            f.channel_instance_id,
            user_id,
            resource,
            f.ceiling_role,
        )
        .await?;
    }

    commit_with_bump(tx).await?;
    Ok(user_id)
}

/// Seeding writes registry tables, so it bumps the registry generation like every other writer, then commits.
async fn commit_with_bump(mut tx: sqlx::Transaction<'_, sqlx::Postgres>) -> anyhow::Result<()> {
    crate::registry_generation::bump(&mut tx).await?;
    tx.commit()
        .await
        .context("committing seed-e2e-fixture transaction")
}

/// Grants `invoke` on `resource` to both `user_id` (the principal's own
/// grant) and `channel_instance_id` (the channel's ceiling) via one fresh
/// role bound to both subjects -- `SqlPolicyEngine::authorize`
/// (crates/policy/src/sql.rs) requires the *intersection* of a principal's
/// grants and its channel's ceiling, so a resource granted to only one of
/// the two is invisible to every turn on this channel instance.
async fn grant_resource(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    channel_instance_id: &str,
    user_id: Uuid,
    resource: &str,
    ceiling_role: &str,
) -> anyhow::Result<()> {
    let role_id: Uuid = sqlx::query_scalar("INSERT INTO role (name) VALUES ($1) RETURNING id")
        .bind(format!("e2e-fixture-{resource}-{}", Uuid::new_v4()))
        .fetch_one(&mut **tx)
        .await
        .context("inserting role")?;
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)")
        .bind(role_id)
        .bind(resource)
        .execute(&mut **tx)
        .await
        .context("inserting role_permission")?;
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(user_id.to_string())
    .execute(&mut **tx)
    .await
    .context("inserting role_binding for the user")?;
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'channel_instance', $2)",
    )
    .bind(role_id)
    .bind(channel_instance_id)
    .execute(&mut **tx)
    .await
    .context("inserting role_binding for the channel ceiling")?;
    // D4 U8(a): every seed-e2e-fixture channel is verification='none'
    // (unverified, hardcoded above) -- D4's authorize()-time cap
    // intersects an unverified channel's ceiling with role
    // unverified-ceiling's own permissions. Without also widening that
    // role here, every fixture-granted resource would become invisible
    // to every e2e/integration test using this fixture the instant D4
    // ships. Idempotent (role_permission's own (role_id, verb, resource)
    // PK, ON CONFLICT DO NOTHING): this command re-runs against the same
    // long-lived database on every invocation (see this function's own
    // doc comment), and unverified-ceiling is a single GLOBAL row this
    // fixture never deletes/recreates (unlike the per-resource role
    // above), so a second grant of the same resource must be a no-op.
    let unverified_ceiling_role_id: Uuid =
        sqlx::query_scalar("SELECT id FROM role WHERE name = $1")
            .bind(ceiling_role)
            .fetch_one(&mut **tx)
            .await
            .with_context(|| {
                format!("looking up the {ceiling_role} role (migrations 0023/0033 must have run)")
            })?;
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2) \
         ON CONFLICT (role_id, verb, resource) DO NOTHING",
    )
    .bind(unverified_ceiling_role_id)
    .bind(resource)
    .execute(&mut **tx)
    .await
    .with_context(|| format!("widening {ceiling_role} for the e2e fixture (U8a)"))?;
    Ok(())
}
