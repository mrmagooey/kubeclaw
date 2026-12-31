//! `authz_audit` access: the single writer (`insert_audit`, used by
//! `crates/policy/src/sql.rs`'s `SqlPolicyEngine::write_audit` for every
//! `authorize()` decision and by `write_gateway_refusal`) and the read
//! side the coordinator's `GET /admin/audit/authz` route
//! (`crates/coordinator/src/admin/audit_routes.rs`) calls (S3-T3,
//! gap-closure audit finding N3). Architecture spec §4.3 frames the audit
//! log as answering "why couldn't Bob use the browser tool?". Only authz
//! decisions (and gateway refusals) write rows; quota refusals do not.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

/// One `authz_audit` row, joined against `"user"` for a human-readable
/// `principal_username` -- mirrors the coordinator's own `quota::
/// list_buckets`'s `LEFT JOIN` pattern for the same reason:
/// `authz_audit.principal` is deliberately NOT
/// foreign-keyed to `"user"` (migration `0004_audit_quota.sql`'s own doc
/// comment -- an audit row must never disappear just because the user it
/// names was later deleted), so a row naming a since-deleted user must
/// still resolve here, just with `principal_username: None` instead of
/// failing the query. The built-in anonymous principal (`0010_anonymous_
/// principal.sql`) is a real `"user"` row with `username = "anonymous"`,
/// so it resolves to `Some("anonymous")` like any other principal -- `None`
/// means "the user this row named no longer exists", not "anonymous".
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AuditRow {
    pub id: i64,
    /// `None` for a row with no principal (e.g. a refused exchange of an unknown token).
    pub principal: Option<Uuid>,
    pub principal_username: Option<String>,
    /// The principal's `integration` flag (the user reference of the admin API); `None` with `principal_username`.
    pub principal_integration: Option<bool>,
    pub resource: String,
    pub verb: String,
    pub verdict: String,
    pub reason: String,
    pub turn_id: Option<String>,
    pub via: Option<String>,
    /// The model's sanitized, UNTRUSTED stated reason for a tool call (migration 0071); `None` for every other row.
    pub rationale: Option<String>,
    /// The subagent run the row was written inside (migration 0072); not a foreign key, so it outlives the run.
    pub agent_run_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

/// Every filter is optional and independently combinable: `principal`
/// (already resolved from a `user` query param by the caller -- the 404 for
/// an unknown username is handled there, not here), `verdict`, `resource`
/// (exact match), `since` (inclusive lower bound on `created_at`), and
/// `before_id` (keyset pagination: rows with `id < before_id`, no offset --
/// simple and index-friendly, per the S3-T3 brief). Newest first
/// (`ORDER BY id DESC`). `principal` is covered by `authz_audit_principal_idx`
/// and `resource` by `authz_audit_resource_idx (resource, id)` (migration
/// 0068); `verdict`/`since` are low-volume ad-hoc filters.
///
/// The WHERE clause is built dynamically so that only present filters appear:
/// a static `($n IS NULL OR col = $n)` shape hides the condition from the
/// planner, and once Postgres switches a cached prepared statement to its
/// generic plan it can no longer use any index (measured: 0.8 ms with the
/// index, ~800 ms without, on 1.18M rows). Every value is still bound.
#[allow(clippy::too_many_arguments)]
pub async fn list_authz_audit(
    pool: &PgPool,
    principal: Option<Uuid>,
    verdict: Option<&str>,
    resource: Option<&str>,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    before_id: Option<i64>,
    limit: i64,
) -> anyhow::Result<Vec<AuditRow>> {
    let rows = build_list_authz_audit(principal, verdict, resource, since, until, before_id, limit)
        .build_query_as()
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// The query `list_authz_audit` runs, unexecuted. Public only so the plan
/// test explains the exact SQL the code produces.
#[doc(hidden)]
pub fn build_list_authz_audit<'a>(
    principal: Option<Uuid>,
    verdict: Option<&'a str>,
    resource: Option<&'a str>,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    before_id: Option<i64>,
    limit: i64,
) -> sqlx::QueryBuilder<'a, sqlx::Postgres> {
    let mut q = sqlx::QueryBuilder::new(AUDIT_SELECT);
    push_audit_filters(&mut q, principal, verdict, resource, since, until);
    if let Some(b) = before_id {
        q.push(" AND a.id < ").push_bind(b);
    }
    q.push(" ORDER BY a.id DESC LIMIT ").push_bind(limit);
    q
}

/// The rows of a SET of principals (docs/specs/2026-12-05-v2-delegated-access.md D6, `GET /v1/delegated/audit`): the same filters,
/// order and keyset as [`list_authz_audit`], with the restriction `a.principal = ANY(principals)` always applied (an empty set matches
/// nothing; a NULL principal never matches). The set is never a caller-chosen filter.
#[allow(clippy::too_many_arguments)]
pub async fn list_authz_audit_for(
    pool: &PgPool,
    principals: &[Uuid],
    verdict: Option<&str>,
    resource: Option<&str>,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    before_id: Option<i64>,
    limit: i64,
) -> anyhow::Result<Vec<AuditRow>> {
    let mut q = sqlx::QueryBuilder::new(AUDIT_SELECT);
    q.push(" AND a.principal = ANY(").push_bind(principals.to_vec()).push(")");
    push_audit_filters(&mut q, None, verdict, resource, since, until);
    if let Some(b) = before_id {
        q.push(" AND a.id < ").push_bind(b);
    }
    q.push(" ORDER BY a.id DESC LIMIT ").push_bind(limit);
    Ok(q.build_query_as().fetch_all(pool).await?)
}

const AUDIT_SELECT: &str = r#"SELECT a.id, a.principal, u.username AS principal_username, u.integration AS principal_integration, a.resource, a.verb,
                  a.verdict, a.reason, a.turn_id, a.via, a.rationale, a.agent_run_id, a.created_at
           FROM authz_audit a
           LEFT JOIN "user" u ON u.id = a.principal AND u.erased_at IS NULL
           WHERE TRUE"#;

/// The filters shared by the list route and the export: `since` is `created_at >=`, `until` is `created_at <`.
fn push_audit_filters<'a>(
    q: &mut sqlx::QueryBuilder<'a, sqlx::Postgres>,
    principal: Option<Uuid>,
    verdict: Option<&'a str>,
    resource: Option<&'a str>,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
) {
    if let Some(p) = principal {
        q.push(" AND a.principal = ").push_bind(p);
    }
    if let Some(v) = verdict {
        q.push(" AND a.verdict = ").push_bind(v);
    }
    if let Some(r) = resource {
        q.push(" AND a.resource = ").push_bind(r);
    }
    if let Some(s) = since {
        q.push(" AND a.created_at >= ").push_bind(s);
    }
    if let Some(u) = until {
        q.push(" AND a.created_at < ").push_bind(u);
    }
}

/// Filters of an audit export (docs/specs/2026-12-01-v2-data-governance.md 7.1); the same meaning as the list route's.
#[derive(Debug, Clone, Default)]
pub struct ExportFilters {
    pub principal: Option<Uuid>,
    pub verdict: Option<String>,
    pub resource: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
}

/// The prefix cutoff of an export batch (spec 7.2): the smallest id created within the last 5 seconds among the 10 000 newest ids, else
/// one past the greatest id. Only ids strictly below it are served. The window bounds the scan (`authz_audit` has no index on
/// `created_at` alone); a window full of young rows only makes the cutoff more conservative. An empty table gives 1.
pub async fn export_cutoff(pool: &PgPool) -> anyhow::Result<i64> {
    let cutoff: i64 = sqlx::query_scalar(EXPORT_CUTOFF_SQL).fetch_one(pool).await?;
    Ok(cutoff)
}

#[doc(hidden)]
pub const EXPORT_CUTOFF_SQL: &str = "SELECT COALESCE(
  (SELECT min(id) FROM (SELECT id, created_at FROM authz_audit ORDER BY id DESC LIMIT 10000) w
    WHERE created_at > now() - interval '5 seconds'),
  (SELECT COALESCE(max(id), 0) + 1 FROM authz_audit))";

/// The batch query `export_batch` runs, unexecuted (public only so the plan test explains the exact SQL): ids in `(after_id, cutoff)`
/// ascending, at most `limit`.
#[doc(hidden)]
pub fn build_export_batch<'a>(
    f: &'a ExportFilters,
    after_id: i64,
    cutoff: i64,
    limit: i64,
) -> sqlx::QueryBuilder<'a, sqlx::Postgres> {
    let mut q = sqlx::QueryBuilder::new(AUDIT_SELECT);
    q.push(" AND a.id > ").push_bind(after_id);
    q.push(" AND a.id < ").push_bind(cutoff);
    push_audit_filters(&mut q, f.principal, f.verdict.as_deref(), f.resource.as_deref(), f.since, f.until);
    q.push(" ORDER BY a.id ASC LIMIT ").push_bind(limit);
    q
}

/// One export batch (spec 7.2): ascending ids greater than `after_id` and below a cutoff computed now (`export_cutoff`), at most `limit`.
/// Each call is its own pool query, so no connection is held between batches. An empty result ends the export.
pub async fn export_batch(pool: &PgPool, f: &ExportFilters, after_id: i64, limit: i64) -> anyhow::Result<Vec<AuditRow>> {
    let cutoff = export_cutoff(pool).await?;
    let rows = build_export_batch(f, after_id, cutoff, limit).build_query_as().fetch_all(pool).await?;
    Ok(rows)
}

/// `INSERT INTO authz_audit` for every row with no model rationale (the column stays NULL). `via` must come only from a
/// verified delegation token's `via` claim, never from request input.
pub async fn insert_audit(
    pool: impl sqlx::PgExecutor<'_>,
    principal: Uuid,
    verb: &str,
    resource: &str,
    verdict: &str,
    reason: &str,
    via: Option<&str>,
) -> anyhow::Result<()> {
    insert_audit_with_rationale(pool, principal, verb, resource, verdict, reason, via, None).await
}

/// The one `INSERT INTO authz_audit` (a decision row), as a struct so new lineage columns do not grow an argument list.
/// `rationale` is the model's sanitized, UNTRUSTED stated reason for the tool call being authorized
/// (docs/specs/2026-11-21-v2-tool-call-rationale.md D10); `agent_run` is the subagent run the request was made inside
/// (docs/specs/2026-11-21-v2-subagents.md Q20), lineage only. Both `None` for every non-model caller.
#[derive(Debug, Clone, Copy)]
pub struct AuditInsert<'a> {
    pub principal: Uuid,
    pub verb: &'a str,
    pub resource: &'a str,
    pub verdict: &'a str,
    pub reason: &'a str,
    pub via: Option<&'a str>,
    pub rationale: Option<&'a str>,
    pub agent_run: Option<Uuid>,
}

pub async fn insert_audit_full(pool: impl sqlx::PgExecutor<'_>, a: &AuditInsert<'_>) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via, rationale, agent_run_id, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now())",
    )
    .bind(a.principal)
    .bind(a.verb)
    .bind(a.resource)
    .bind(a.verdict)
    .bind(a.reason)
    .bind(a.via)
    .bind(a.rationale)
    .bind(a.agent_run)
    .execute(pool)
    .await?;
    Ok(())
}

/// The detail row of an admin RBAC mutation (docs/reviews/2026-12-06-rbac-review-triage.md F3): principal the operator, verb `admin`,
/// verdict `allow`, via `admin`, `resource` naming the thing changed (`role:<name>`, `binding:<role>/<kind>/<subject>`, `group:<name>`,
/// `user:<name>`, `identity:<provider>/<subject>`) and `reason` the change. Callers write it in the transaction of the change. Both texts
/// are scrubbed and cut (`scrub_audit_text`): names can be OIDC-provisioned and a permission list is unbounded.
pub async fn insert_admin_detail(
    db: impl sqlx::PgExecutor<'_>,
    actor: Uuid,
    resource: &str,
    reason: &str,
) -> anyhow::Result<()> {
    let (resource, reason) = (scrub_audit_text(resource, 512), scrub_audit_text(reason, 4000));
    insert_audit(db, actor, "admin", &resource, "allow", &reason, Some("admin")).await
}

/// The deny row of a refused admin escalation attempt (F3): verb `admin`, verdict `deny`, via `admin`. Not transactional: the request
/// is refused whether or not the row is written.
pub async fn insert_admin_refusal(
    db: impl sqlx::PgExecutor<'_>,
    actor: Uuid,
    resource: &str,
    reason: &str,
) -> anyhow::Result<()> {
    let (resource, reason) = (scrub_audit_text(resource, 512), scrub_audit_text(reason, 4000));
    insert_audit(db, actor, "admin", &resource, "deny", &reason, Some("admin")).await
}

/// `insert_audit_full` with no lineage; kept for the positional callers.
#[allow(clippy::too_many_arguments)]
pub async fn insert_audit_with_rationale(
    pool: impl sqlx::PgExecutor<'_>,
    principal: Uuid,
    verb: &str,
    resource: &str,
    verdict: &str,
    reason: &str,
    via: Option<&str>,
    rationale: Option<&str>,
) -> anyhow::Result<()> {
    insert_audit_full(
        pool,
        &AuditInsert { principal, verb, resource, verdict, reason, via, rationale, agent_run: None },
    )
    .await
}

/// D10 (docs/specs/2026-12-05-v2-delegated-access.md): the FIRST delivery of an approval's arguments to a delegate writes one
/// `authz_audit` row (principal = the owner, verb `read`, resource `approval:<id>`, via `delegate:<uuid>`, reason naming the grant). Later
/// calls for the same pair write nothing: the check and the insert run under one advisory lock keyed by the pair, so concurrent reads
/// write one row, and the answer survives a restart. An error means the row may be missing, and the caller must not deliver.
pub async fn insert_delegate_argument_read(
    pool: &PgPool,
    owner: Uuid,
    delegate: Uuid,
    approval_id: Uuid,
    grant_id: Uuid,
) -> anyhow::Result<bool> {
    let (resource, via) = (format!("approval:{approval_id}"), format!("delegate:{delegate}"));
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("delegate_argument_read:{resource}:{via}"))
        .execute(&mut *tx)
        .await?;
    let seen: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM authz_audit WHERE resource = $1 AND verb = 'read' AND via = $2 AND principal = $3)",
    )
    .bind(&resource)
    .bind(&via)
    .bind(owner)
    .fetch_one(&mut *tx)
    .await?;
    if seen {
        return Ok(false);
    }
    insert_audit(
        &mut *tx,
        owner,
        "read",
        &resource,
        "allow",
        &format!("delegate read the arguments of an approval (grant {grant_id})"),
        Some(&via),
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Cycle E (O10): the audit row of the first delivery of an approval's arguments to an API key through the run routes
/// (`GET /v1/agent-runs/:id/approval`, `GET /v1/tool-calls/:id/approval`, the `approval.created` of a run's event stream): principal the
/// owner, verb `read`, resource `approval:<id>`, `via` `api_key:<key id>`. Once per (key, approval), durable, under one advisory lock
/// (the check and the insert), like [`insert_delegate_argument_read`]. An error means the row may be missing: the caller must not deliver.
pub async fn insert_key_argument_read(pool: &PgPool, owner: Uuid, key_id: Uuid, approval_id: Uuid) -> anyhow::Result<bool> {
    let (resource, via) = (format!("approval:{approval_id}"), format!("api_key:{key_id}"));
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("key_argument_read:{resource}:{via}"))
        .execute(&mut *tx)
        .await?;
    let seen: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM authz_audit WHERE resource = $1 AND verb = 'read' AND via = $2 AND principal = $3)",
    )
    .bind(&resource)
    .bind(&via)
    .bind(owner)
    .fetch_one(&mut *tx)
    .await?;
    if seen {
        return Ok(false);
    }
    insert_audit(&mut *tx, owner, "read", &resource, "allow", "API key read the arguments of a pending approval of a run", Some(&via)).await?;
    tx.commit().await?;
    Ok(true)
}

/// O6: one row per `(target, grant)` for a delegate's read of `resource` (`delegated:<surface>`): principal the target, verb `read`,
/// verdict `allow`, `via` `delegate:<uuid>`, reason naming the grant. One statement, so the rows of one request are written together
/// or not at all. No rows for an empty `reads`.
pub async fn insert_delegated_reads(pool: &PgPool, delegate: Uuid, resource: &str, reads: &[(Uuid, Uuid)]) -> anyhow::Result<()> {
    if reads.is_empty() {
        return Ok(());
    }
    let (targets, grants): (Vec<Uuid>, Vec<Uuid>) = reads.iter().copied().unzip();
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via, created_at) \
         SELECT t.target, 'read', $1, 'allow', 'delegated read (grant ' || t.grant_id::text || ')', $2, now() \
         FROM unnest($3::uuid[], $4::uuid[]) AS t(target, grant_id)",
    )
    .bind(resource)
    .bind(format!("delegate:{delegate}"))
    .bind(&targets)
    .bind(&grants)
    .execute(pool)
    .await?;
    Ok(())
}

/// A failed or throttled `POST /v1/session` (forgejo #2). There is no
/// verified principal, so `principal` is NULL and the attempted username goes
/// in `reason` (control characters replaced, cut to 64 chars) beside the
/// source IP; `class` is `bad_credentials` or `throttled`. Never the password.
pub async fn insert_login_failure_audit(
    pool: &PgPool,
    class: &str,
    username: &str,
    ip: &str,
) -> anyhow::Result<()> {
    let username: String = username
        .chars()
        .take(64)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at) \
         VALUES (NULL, 'admin', 'admin:login', 'deny', $1, now())",
    )
    .bind(format!("{class} username={username} ip={ip}"))
    .execute(pool)
    .await?;
    Ok(())
}

/// The token-exchange audit writer (G6a, spec §14): like `insert_audit` but the principal and `via` are optional (a
/// refusal before the ServiceAccount is verified names no principal, and `via` is only ever set from an
/// apiserver-verified ServiceAccount). Verb is always `invoke`.
pub async fn insert_exchange_audit(
    pool: &PgPool,
    principal: Option<Uuid>,
    resource: &str,
    verdict: &str,
    reason: &str,
    via: Option<&str>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via, created_at) \
         VALUES ($1, 'invoke', $2, $3, $4, $5, now())",
    )
    .bind(principal)
    .bind(resource)
    .bind(verdict)
    .bind(reason)
    .bind(via)
    .execute(pool)
    .await?;
    Ok(())
}

/// A system-originated event with no acting principal (`principal` NULL). Verb is `admin` (the verb CHECK allows
/// invoke/read/admin and the export verbs write/delete; `admin` is what the lifecycle worker's rows use), verdict `allow`. #155 uses it for
/// `channel_delivery_failed`.
pub async fn insert_system_audit(
    db: impl sqlx::PgExecutor<'_>,
    resource: &str,
    reason: &str,
    via: Option<&str>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via, created_at) \
         VALUES (NULL, 'admin', $1, 'allow', $2, $3, now())",
    )
    .bind(resource)
    .bind(reason)
    .bind(via)
    .execute(db)
    .await?;
    Ok(())
}

/// G7 identity/key/link/scheme-change audit (spec section 12): like `insert_exchange_audit` (verb fixed `invoke`), `via` set by the
/// coordinator (`channel:<instance>` for channel-originated events), never from request input.
pub async fn insert_identity_audit(
    pool: &PgPool,
    principal: Option<Uuid>,
    resource: &str,
    verdict: &str,
    reason: &str,
    via: Option<&str>,
) -> anyhow::Result<()> {
    insert_exchange_audit(pool, principal, resource, verdict, reason, via).await
}

/// Makes untrusted text (an OIDC subject, a username, a group name) safe to put in an `authz_audit` reason/resource:
/// every control character (NUL included, which Postgres rejects in TEXT), line/paragraph separator and bidi control becomes `_`,
/// then the result is cut to `max_chars` characters.
pub fn scrub_audit_text(s: &str, max_chars: usize) -> String {
    s.chars()
        .map(|c| {
            let hostile = c.is_control()
                || matches!(c, '\u{2028}' | '\u{2029}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
            if hostile { '_' } else { c }
        })
        .take(max_chars)
        .collect()
}

/// Spec §4.7 step 7: a gateway refusal at steps 4-6 (depth, mode/liveness,
/// declared) after a verified `sub` is never invisible -- it writes the
/// same deny row `authorize()` would, carrying `via`. `via` must come only
/// from a verified delegation token's `via` claim, never from request
/// input. Quota refusals are NOT audited and never reach here.
/// Whether a turn was cancelled by a principal or an admin (`turn:<id>` / `turn cancelled by ...`, written by
/// `audit_turn_cancel` BEFORE the cancelled turn returns). The delivery worker uses it to tell a follow-up the user
/// cancelled from one that merely failed.
pub async fn turn_was_cancelled(pool: &PgPool, turn_id: &str) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM authz_audit WHERE resource = $1 AND reason LIKE 'turn cancelled by %')",
    )
    .bind(format!("turn:{turn_id}"))
    .fetch_one(pool)
    .await?)
}

pub async fn write_gateway_refusal(
    pool: &PgPool,
    principal: Uuid,
    via: &str,
    resource: &str,
    reason: &str,
    agent_run: Option<Uuid>,
) -> anyhow::Result<()> {
    insert_audit_full(
        pool,
        &AuditInsert {
            principal,
            verb: "invoke",
            resource,
            verdict: "deny",
            reason,
            via: Some(via),
            rationale: None,
            agent_run,
        },
    )
    .await
}

/// An `allow` row noting a call a rollout switch let through that would otherwise have been refused (`reason` is the refusal
/// code plus `_audit`). The sibling of [`write_gateway_refusal`].
pub async fn write_gateway_audit_note(
    pool: &PgPool,
    principal: Uuid,
    via: &str,
    resource: &str,
    reason: &str,
    agent_run: Option<Uuid>,
) -> anyhow::Result<()> {
    insert_audit_full(
        pool,
        &AuditInsert {
            principal,
            verb: "invoke",
            resource,
            verdict: "allow",
            reason,
            via: Some(via),
            rationale: None,
            agent_run,
        },
    )
    .await
}

/// One tool-approval decision (spec 5): `allow` only for `approved`, `deny` for every other reason. The arguments and
/// the approval code are never written.
pub async fn insert_approval_audit(
    pool: &PgPool,
    principal: Uuid,
    qualified_tool: &str,
    reason: &str,
    turn_id: Option<&str>,
    via: &str,
    rationale: Option<&str>,
    agent_run: Option<Uuid>,
) -> anyhow::Result<()> {
    insert_approval_audit_in(pool, principal, qualified_tool, reason, turn_id, via, rationale, agent_run).await
}

/// `insert_approval_audit` on a caller-chosen executor, so a resolution can write it in the same transaction as the
/// `approval_request` update (spec section 3).
pub async fn insert_approval_audit_in(
    exec: impl sqlx::PgExecutor<'_>,
    principal: Uuid,
    qualified_tool: &str,
    reason: &str,
    turn_id: Option<&str>,
    via: &str,
    rationale: Option<&str>,
    agent_run: Option<Uuid>,
) -> anyhow::Result<()> {
    let verdict = if reason == "approved" {
        "allow"
    } else {
        "deny"
    };
    sqlx::query(
        "INSERT INTO authz_audit (principal, resource, verb, verdict, reason, turn_id, via, rationale, agent_run_id, created_at) \
         VALUES ($1, $2, 'invoke', $3, $4, $5, $6, $7, $8, now())",
    )
    .bind(principal)
    .bind(format!("approval:{qualified_tool}"))
    .bind(verdict)
    .bind(reason)
    .bind(turn_id)
    .bind(via)
    .bind(rationale)
    .bind(agent_run)
    .execute(exec)
    .await?;
    Ok(())
}

/// A `first_use` sandbox call skipped the approval gate because its command was already approved in this warm sandbox. One `allow`
/// row on the sandbox's own resource; the arguments are never written.
pub async fn insert_sandbox_first_use_preapproved(
    pool: &PgPool,
    principal: Uuid,
    sandbox: &str,
    turn_id: Option<&str>,
    via: &str,
    agent_run: Option<Uuid>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO authz_audit (principal, resource, verb, verdict, reason, turn_id, via, agent_run_id, created_at) \
         VALUES ($1, $2, 'invoke', 'allow', 'sandbox.first_use_preapproved', $3, $4, $5, now())",
    )
    .bind(principal)
    .bind(format!("sandbox:{sandbox}"))
    .bind(turn_id)
    .bind(via)
    .bind(agent_run)
    .execute(pool)
    .await?;
    Ok(())
}

/// One non-pass guard outcome (guard-hooks spec 8): `allow` only for `result_replaced`, `reply_replaced`,
/// `reply_rich_dropped`, `call_rewritten` and `call_asked`, `deny` for every other reason. The resource prefix `guard:` differs from `capability:` so no
/// authorization-denial query misreads these rows. The hook arguments, content, message and replacement text are never
/// written.
pub async fn insert_guard_audit(
    pool: &PgPool,
    principal: Uuid,
    capability: &str,
    reason: &str,
    turn_id: &str,
    via: &str,
) -> anyhow::Result<()> {
    insert_guard_audit_in_run(pool, principal, capability, reason, turn_id, via, None).await
}

/// `insert_guard_audit` with the subagent run the guarded call belongs to (docs/specs/2026-11-21-v2-subagents.md Q20): lineage only,
/// `None` for every call outside a run. The verdict is classified by an exact match on `reason`, so a suffixed reason would be
/// stored as `deny`: the digest row of a rewritten call goes through `insert_guard_digest_audit`.
pub async fn insert_guard_audit_in_run(
    pool: &PgPool,
    principal: Uuid,
    capability: &str,
    reason: &str,
    turn_id: &str,
    via: &str,
    agent_run: Option<Uuid>,
) -> anyhow::Result<()> {
    let verdict = if matches!(reason, "result_replaced" | "reply_replaced" | "reply_rich_dropped" | "call_rewritten" | "call_asked") {
        "allow"
    } else {
        "deny"
    };
    sqlx::query(
        "INSERT INTO authz_audit (principal, resource, verb, verdict, reason, turn_id, via, agent_run_id, created_at) \
         VALUES ($1, $2, 'invoke', $3, $4, $5, $6, $7, now())",
    )
    .bind(principal)
    .bind(format!("guard:{capability}"))
    .bind(verdict)
    .bind(reason)
    .bind(turn_id)
    .bind(via)
    .bind(agent_run)
    .execute(pool)
    .await?;
    Ok(())
}

/// Prefix of the reason of the extra row a rewritten tool call writes; the 16 hex characters of the digest follow.
pub const GUARD_DIGEST_REASON_PREFIX: &str = "call_rewritten_digest;args_sha256=";

/// The digest row of a rewritten tool call: resource `guard:<capability>`, verb `invoke`, verdict `allow`, reason
/// `call_rewritten_digest;args_sha256=<digest16>`. A separate function because `insert_guard_audit_in_run` classifies the verdict by an
/// exact match on the reason, so a suffixed reason would be written as `deny`. `digest16` must be 16 lowercase hex characters
/// (`Err` otherwise, nothing written). The arguments themselves are never written.
pub async fn insert_guard_digest_audit(
    pool: &PgPool,
    principal: Uuid,
    capability: &str,
    digest16: &str,
    turn_id: &str,
    via: &str,
    agent_run: Option<Uuid>,
) -> anyhow::Result<()> {
    if digest16.len() != 16 || !digest16.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        anyhow::bail!("guard digest must be 16 lowercase hex characters");
    }
    sqlx::query(
        "INSERT INTO authz_audit (principal, resource, verb, verdict, reason, turn_id, via, agent_run_id, created_at) \
         VALUES ($1, $2, 'invoke', 'allow', $3, $4, $5, $6, now())",
    )
    .bind(principal)
    .bind(format!("guard:{capability}"))
    .bind(format!("{GUARD_DIGEST_REASON_PREFIX}{digest16}"))
    .bind(turn_id)
    .bind(via)
    .bind(agent_run)
    .execute(pool)
    .await?;
    Ok(())
}

/// One hook-notice outcome (hook-notices spec 4.7), written on the ENQUEUE transaction's connection so "a row was inserted" and
/// "its audit row exists" cannot diverge. `allow` only for `notice_queued`; `notice_rate_limited` is a `deny`. The resource prefix
/// `notice:` differs from `capability:` and `guard:` so no authorization-denial query misreads these rows. The notice text is never
/// written.
pub async fn insert_notice_audit(
    conn: &mut sqlx::PgConnection,
    principal: Uuid,
    capability: &str,
    reason: &str,
    turn_id: Option<&str>,
    channel_instance: &str,
) -> anyhow::Result<()> {
    let verdict = if reason == "notice_queued" { "allow" } else { "deny" };
    sqlx::query(
        "INSERT INTO authz_audit (principal, resource, verb, verdict, reason, turn_id, via, created_at) \
         VALUES ($1, $2, 'invoke', $3, $4, $5, $6, now())",
    )
    .bind(principal)
    .bind(format!("notice:{capability}"))
    .bind(verdict)
    .bind(reason)
    .bind(turn_id)
    .bind(format!("channel:{channel_instance}"))
    .execute(conn)
    .await?;
    Ok(())
}

/// A scheduler deny row: `(principal, 'invoke', resource, 'deny', reason, now())`, no via.
pub async fn insert_schedule_deny_audit(
    db: impl sqlx::PgExecutor<'_>,
    principal: Uuid,
    resource: &str,
    reason: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at)
        VALUES ($1, 'invoke', $2, 'deny', $3, now())
        "#,
    )
    .bind(principal)
    .bind(resource)
    .bind(reason)
    .execute(db)
    .await?;
    Ok(())
}

/// A tool-output-rule row: `(principal, 'invoke', resource, verdict, reason, via 'tool_output_rules', agent_run_id,
/// now())`.
pub async fn insert_tool_output_rule_audit(
    db: impl sqlx::PgExecutor<'_>,
    principal: Option<Uuid>,
    resource: &str,
    verdict: &str,
    reason: &str,
    agent_run: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via, agent_run_id, created_at) \
         VALUES ($1, 'invoke', $2, $3, $4, 'tool_output_rules', $5, now())",
    )
    .bind(principal)
    .bind(resource)
    .bind(verdict)
    .bind(reason)
    .bind(agent_run)
    .execute(db)
    .await?;
    Ok(())
}

/// A turn-cancel row: `(principal, resource, verb, 'allow', reason, turn_id)`; `created_at` takes the column default.
pub async fn insert_turn_cancel_audit(
    db: impl sqlx::PgExecutor<'_>,
    principal: Option<Uuid>,
    resource: &str,
    verb: &str,
    reason: &str,
    turn_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO authz_audit (principal, resource, verb, verdict, reason, turn_id) \
         VALUES ($1, $2, $3, 'allow', $4, $5)",
    )
    .bind(principal)
    .bind(resource)
    .bind(verb)
    .bind(reason)
    .bind(turn_id)
    .execute(db)
    .await?;
    Ok(())
}

#[cfg(test)]
mod scrub_tests {
    use super::scrub_audit_text;

    #[test]
    fn scrub_replaces_hostile_characters_and_truncates_on_char_boundaries() {
        assert_eq!(scrub_audit_text("a\0b\nc\u{202E}d\u{2028}e\u{2066}f\u{200F}g", 100), "a_b_c_d_e_f_g");
        assert_eq!(scrub_audit_text("x;user=y", 100), "x;user=y", "';' is ordinary text");
        // Multi-byte chars count as one each; the cut never splits one.
        assert_eq!(scrub_audit_text("ééé€", 3), "ééé");
        assert_eq!(scrub_audit_text("ééé€", 4), "ééé€");
        assert_eq!(scrub_audit_text("abc", 0), "");
    }
}
