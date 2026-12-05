//! Delegated access grants (docs/specs/2026-12-05-v2-delegated-access.md D1, D2, D3, D11, D13): a row of `access_grant` lets a named
//! delegate user see, and for `approvals_decide` decide, a named target user's data. This module is the only code that reads the table.
//!
//! Every "what may this delegate see" question goes through [`active_for_delegate`] or [`active_grant`]; both build on one SQL
//! fragment ([`ACTIVE`]), the only place the "active" rule is written. A grant is active when it is not revoked, not expired, its target is enabled, the
//! delegate is enabled, not erased and not an integration user, and the target is not erased. A grant never changes state by itself
//! beyond that: expiry is a comparison with `now()` at read time, so there is no sweep.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

/// What a grant lets the delegate do with the target's data (D2). The stored and wire form is [`Scope::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Scope {
    ApprovalsRead,
    /// Approve or deny a pending approval of the target; implies `ApprovalsRead` (see [`covers`]).
    ApprovalsDecide,
    Activity,
    RunsRead,
    UsageRead,
    AuditRead,
}

/// Every scope, in the order the spec lists them.
pub const ALL_SCOPES: [Scope; 6] = [
    Scope::ApprovalsRead,
    Scope::ApprovalsDecide,
    Scope::Activity,
    Scope::RunsRead,
    Scope::UsageRead,
    Scope::AuditRead,
];

impl Scope {
    /// The stored and wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::ApprovalsRead => "approvals_read",
            Scope::ApprovalsDecide => "approvals_decide",
            Scope::Activity => "activity",
            Scope::RunsRead => "runs_read",
            Scope::UsageRead => "usage_read",
            Scope::AuditRead => "audit_read",
        }
    }

    /// The scope named `s` (exact, lower case), or `None`.
    pub fn parse(s: &str) -> Option<Scope> {
        ALL_SCOPES.into_iter().find(|scope| scope.as_str() == s)
    }
}

/// True when holding `scopes` allows `wanted`: the scope itself, or `approvals_decide` for `approvals_read`.
pub fn covers(scopes: &[Scope], wanted: Scope) -> bool {
    scopes.contains(&wanted)
        || (wanted == Scope::ApprovalsRead && scopes.contains(&Scope::ApprovalsDecide))
}

/// One grant with both sides' names and labels. `scopes` holds stored names; [`GrantRow::scope_set`] parses them.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct GrantRow {
    pub id: Uuid,
    pub delegate_id: Uuid,
    pub delegate_username: String,
    pub delegate_integration: bool,
    pub target_id: Uuid,
    pub target_username: String,
    pub target_integration: bool,
    pub scopes: Vec<String>,
    pub granted_by: Uuid,
    pub granted_by_username: String,
    pub granted_by_integration: bool,
    pub reason: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    /// The [`ACTIVE`] rule evaluated by the database at read time (the grant gives the delegate access now).
    pub active: bool,
}

impl GrantRow {
    /// The stored scopes as [`Scope`] values (an unknown stored name cannot occur: the table CHECK forbids it).
    pub fn scope_set(&self) -> Vec<Scope> {
        self.scopes.iter().filter_map(|s| Scope::parse(s)).collect()
    }

    /// True when this grant allows `wanted` ([`covers`] over its scopes).
    pub fn covers(&self, wanted: Scope) -> bool {
        covers(&self.scope_set(), wanted)
    }

    /// The row's own state at `now`: not revoked and not expired. It does NOT look at the users (disabled, erased, integration); for
    /// "may this delegate see this target" use [`active_grant`] or [`active_for_delegate`].
    pub fn in_force(&self, now: DateTime<Utc>) -> bool {
        self.revoked_at.is_none() && self.expires_at.is_none_or(|e| e > now)
    }
}

/// Input of [`create`]. `scopes` must be non-empty; duplicates are dropped. The caller has already checked the operator's rights (D7).
#[derive(Debug, Clone)]
pub struct NewGrant {
    pub delegate_id: Uuid,
    pub target_id: Uuid,
    pub scopes: Vec<Scope>,
    /// The operator creating the grant.
    pub granted_by: Uuid,
    pub reason: String,
    pub expires_at: Option<DateTime<Utc>>,
}

/// Why [`create`] refused (all map to a 4xx; none wrote anything).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Delegate and target are the same user.
    SameUser,
    /// The operator is the delegate (D8).
    GrantorIsDelegate,
    /// `scopes` is empty.
    NoScopes,
    /// `reason` is empty or blank.
    EmptyReason,
    /// The delegate is an integration user (D11).
    DelegateIsIntegration,
    /// The delegate does not exist, is not active, is erased, or is the anonymous principal or a service principal.
    DelegateUnavailable,
    /// The target does not exist, is not active, is erased, or is the anonymous principal or a service principal.
    TargetUnavailable,
}

impl Refusal {
    /// A stable snake_case code for error bodies.
    pub fn code(self) -> &'static str {
        match self {
            Refusal::SameUser => "same_user",
            Refusal::GrantorIsDelegate => "grantor_is_delegate",
            Refusal::NoScopes => "no_scopes",
            Refusal::EmptyReason => "empty_reason",
            Refusal::DelegateIsIntegration => "delegate_is_integration",
            Refusal::DelegateUnavailable => "delegate_unavailable",
            Refusal::TargetUnavailable => "target_unavailable",
        }
    }
}

/// Result of [`create`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateOutcome {
    Created(Box<GrantRow>),
    /// An unrevoked, unexpired grant for the pair exists (D13: change scopes by revoke plus create).
    Exists,
    Refused(Refusal),
}

/// Filter of [`list`]. `active` applies the same rule as [`active_for_delegate`]: `Some(true)` only active grants, `Some(false)` only
/// the others, `None` all. It is applied in the query, before the limit.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListFilter {
    pub delegate: Option<Uuid>,
    pub target: Option<Uuid>,
    pub active: Option<bool>,
}

/// The one definition of "active" (aliases: `g` grant, `d` delegate user, `t` target user), as a macro so `concat!` can build the
/// select list and the filters from the same text. A disabled target makes the grant inactive until it is enabled again (O4). Both sides must be human users other than the anonymous principal (F8,
/// docs/reviews/2026-12-06-rbac-review-triage.md; the literal is [`crate::ANONYMOUS_PRINCIPAL`], pinned by a unit test).
macro_rules! active_sql {
    () => {
        "g.revoked_at IS NULL AND (g.expires_at IS NULL OR g.expires_at > now()) \
         AND d.status = 'active' AND d.erased_at IS NULL AND NOT d.integration AND t.status = 'active' AND t.erased_at IS NULL \
         AND d.kind = 'human' AND t.kind = 'human' \
         AND d.id <> '00000000-0000-0000-0000-000000000001' AND t.id <> '00000000-0000-0000-0000-000000000001'"
    };
}

/// [`active_sql`] as a value, for the filters.
const ACTIVE: &str = active_sql!();

/// The SQL predicate "grant `{G}` is active, is held by delegate `{D}`, targets `{OWNER}` and carries `approvals_decide`", for the one
/// write that records a delegate's decision (docs/specs/2026-12-05-v2-delegated-access.md D9, D10): the grant is re-read INSIDE the
/// decision's statement, so a revoke that lands between the route's check and the write wins. `{G}`, `{D}` and `{OWNER}` are replaced by
/// [`decider_grant_sql`].
const DECIDER_GRANT: &str = concat!(
    r#"EXISTS (SELECT 1 FROM access_grant g JOIN "user" d ON d.id = g.delegate_id JOIN "user" t ON t.id = g.target_id
        WHERE g.id = {G} AND g.delegate_id = {D} AND g.target_id = {OWNER} AND 'approvals_decide' = ANY(g.scopes) AND "#,
    active_sql!(),
    ")"
);

/// [`DECIDER_GRANT`] with the grant id and delegate id parameters (`$n`) and the owner column of the table being written.
pub(crate) fn decider_grant_sql(
    grant_param: &str,
    delegate_param: &str,
    owner_column: &str,
) -> String {
    DECIDER_GRANT
        .replace("{G}", grant_param)
        .replace("{D}", delegate_param)
        .replace("{OWNER}", owner_column)
}

/// Select list and joins shared by every read: `g` grant, `d` delegate, `t` target, `b` grantor; `active` is the rule evaluated.
const SELECT: &str = concat!(
    r#"SELECT g.id, g.delegate_id, d.username AS delegate_username, d.integration AS delegate_integration,
        g.target_id, t.username AS target_username, t.integration AS target_integration, g.scopes,
        g.granted_by, b.username AS granted_by_username, b.integration AS granted_by_integration, g.reason, g.created_at, g.expires_at, g.revoked_at,
        ("#,
    active_sql!(),
    r#") AS active
    FROM access_grant g
    JOIN "user" d ON d.id = g.delegate_id
    JOIN "user" t ON t.id = g.target_id
    JOIN "user" b ON b.id = g.granted_by"#
);

/// Creates a grant. In one transaction: validates both users (locked `FOR SHARE`), revokes an EXPIRED unrevoked grant of the pair (so
/// it does not block the new one; `revoked_by` is the grantor), then inserts. An unexpired unrevoked grant of the pair gives
/// [`CreateOutcome::Exists`], also when a concurrent create wins the partial unique index.
pub async fn create(pool: &PgPool, new: &NewGrant) -> anyhow::Result<CreateOutcome> {
    if let Some(r) = check_input(new) {
        return Ok(CreateOutcome::Refused(r));
    }
    let mut tx = pool.begin().await?;
    if let Some(r) = check_users(&mut tx, new).await? {
        return Ok(CreateOutcome::Refused(r));
    }
    sqlx::query(
        "UPDATE access_grant SET revoked_at = now(), revoked_by = $3 \
         WHERE delegate_id = $1 AND target_id = $2 AND revoked_at IS NULL AND expires_at IS NOT NULL AND expires_at <= now()",
    )
    .bind(new.delegate_id)
    .bind(new.target_id)
    .bind(new.granted_by)
    .execute(&mut *tx)
    .await?;
    let mut scopes: Vec<&str> = new.scopes.iter().map(|s| s.as_str()).collect();
    scopes.sort_unstable();
    scopes.dedup();
    let id: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO access_grant (delegate_id, target_id, scopes, granted_by, reason, expires_at) VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (delegate_id, target_id) WHERE revoked_at IS NULL DO NOTHING RETURNING id",
    )
    .bind(new.delegate_id)
    .bind(new.target_id)
    .bind(&scopes)
    .bind(new.granted_by)
    .bind(&new.reason)
    .bind(new.expires_at)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(id) = id else {
        return Ok(CreateOutcome::Exists);
    };
    let row = fetch_one(&mut tx, id).await?;
    audit_row(&mut tx, new.granted_by, &describe("created", &row)).await?;
    tx.commit().await?;
    Ok(CreateOutcome::Created(Box::new(row)))
}

fn check_input(new: &NewGrant) -> Option<Refusal> {
    if new.delegate_id == new.target_id {
        Some(Refusal::SameUser)
    } else if new.granted_by == new.delegate_id {
        Some(Refusal::GrantorIsDelegate)
    } else if new.scopes.is_empty() {
        Some(Refusal::NoScopes)
    } else if new.reason.trim().is_empty() {
        Some(Refusal::EmptyReason)
    } else {
        None
    }
}

/// Locks and checks delegate and target: both must exist, be active, not erased, human and not the anonymous principal (F8); the
/// delegate must not be an integration user.
async fn check_users(
    tx: &mut sqlx::PgConnection,
    new: &NewGrant,
) -> anyhow::Result<Option<Refusal>> {
    let rows: Vec<(Uuid, bool, bool)> = sqlx::query_as(
        r#"SELECT id, status = 'active' AND erased_at IS NULL AND kind = 'human' AND id <> $2, integration
           FROM "user" WHERE id = ANY($1) ORDER BY id FOR SHARE"#,
    )
    .bind([new.delegate_id, new.target_id].as_slice())
    .bind(crate::ANONYMOUS_PRINCIPAL)
    .fetch_all(&mut *tx)
    .await?;
    let find = |id| rows.iter().find(|r| r.0 == id);
    Ok(match (find(new.delegate_id), find(new.target_id)) {
        (Some((_, true, integration)), Some((_, true, _))) => {
            integration.then_some(Refusal::DelegateIsIntegration)
        }
        (Some((_, true, _)), _) => Some(Refusal::TargetUnavailable),
        _ => Some(Refusal::DelegateUnavailable),
    })
}

async fn fetch_one(tx: &mut sqlx::PgConnection, id: Uuid) -> anyhow::Result<GrantRow> {
    Ok(sqlx::query_as(&format!("{SELECT} WHERE g.id = $1"))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?)
}

/// Revokes grant `id` (kept as history) and returns it as revoked; `None` when the id is unknown or the grant is already revoked.
/// The detail audit row is written in the same transaction.
pub async fn revoke(pool: &PgPool, id: Uuid, revoked_by: Uuid) -> anyhow::Result<Option<GrantRow>> {
    let mut tx = pool.begin().await?;
    let done: Option<Uuid> = sqlx::query_scalar(
        "UPDATE access_grant SET revoked_at = now(), revoked_by = $2 WHERE id = $1 AND revoked_at IS NULL RETURNING id",
    )
    .bind(id)
    .bind(revoked_by)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(id) = done else { return Ok(None) };
    let row = fetch_one(&mut tx, id).await?;
    audit_row(&mut tx, revoked_by, &describe("revoked", &row)).await?;
    tx.commit().await?;
    Ok(Some(row))
}

/// The detail `authz_audit` row of a create or revoke (D8): the operator, resource `admin:access_grants`, naming grant, delegate,
/// target and scopes. Written in the transaction of the change, so a grant never exists or ends without it.
async fn audit_row(
    tx: &mut sqlx::PgConnection,
    operator: Uuid,
    reason: &str,
) -> anyhow::Result<()> {
    crate::audit::insert_audit(
        &mut *tx,
        operator,
        "admin",
        "admin:access_grants",
        "allow",
        reason,
        Some("admin"),
    )
    .await
}

fn describe(verb: &str, g: &GrantRow) -> String {
    format!(
        "access grant {verb}: id={} delegate={} target={} scopes={}",
        g.id,
        g.delegate_username,
        g.target_username,
        g.scopes.join(",")
    )
}

/// One grant by id, active or not (operator view).
pub async fn get(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<GrantRow>> {
    Ok(sqlx::query_as(&format!("{SELECT} WHERE g.id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await?)
}

/// A keyset position in the grant lists: the last row returned, in `created_at DESC, id DESC` order.
pub type After = (DateTime<Utc>, Uuid);

/// One page of the operator listing: newest first (`created_at`, then `id`, both descending), the rows strictly after `after`, at most
/// `limit` of them. The filters, `active` included, apply in the query, so a page is never short because of them.
pub async fn list_page(
    pool: &PgPool,
    filter: ListFilter,
    after: Option<After>,
    limit: i64,
) -> anyhow::Result<Vec<GrantRow>> {
    let sql = format!(
        "{SELECT} WHERE ($1::uuid IS NULL OR g.delegate_id = $1) AND ($2::uuid IS NULL OR g.target_id = $2) \
         AND ($3::bool IS NULL OR $3 = ({ACTIVE})) \
         AND ($4::timestamptz IS NULL OR (g.created_at, g.id) < ($4, $5)) \
         ORDER BY g.created_at DESC, g.id DESC LIMIT $6"
    );
    Ok(sqlx::query_as(&sql)
        .bind(filter.delegate)
        .bind(filter.target)
        .bind(filter.active)
        .bind(after.map(|a| a.0))
        .bind(after.map(|a| a.1))
        .bind(limit)
        .fetch_all(pool)
        .await?)
}

/// One page of the grants (active and past) in which `target_id` is the target, newest first like [`list_page`]: the "who can see me"
/// view (D14). Rows are not filtered by the delegate's state; each carries the `active` flag.
pub async fn list_for_target(
    pool: &PgPool,
    target_id: Uuid,
    after: Option<After>,
    limit: i64,
) -> anyhow::Result<Vec<GrantRow>> {
    let sql = format!(
        "{SELECT} WHERE g.target_id = $1 AND ($2::timestamptz IS NULL OR (g.created_at, g.id) < ($2, $3)) \
         ORDER BY g.created_at DESC, g.id DESC LIMIT $4"
    );
    Ok(sqlx::query_as(&sql)
        .bind(target_id)
        .bind(after.map(|a| a.0))
        .bind(after.map(|a| a.1))
        .bind(limit)
        .fetch_all(pool)
        .await?)
}

/// Which of `ids` are enabled, not-erased users (the operator list's `grantor_qualifies` needs the creator to be one; O4).
pub async fn enabled_users(
    pool: &PgPool,
    ids: &[Uuid],
) -> anyhow::Result<std::collections::HashSet<Uuid>> {
    let rows: Vec<Uuid> = sqlx::query_scalar(
        r#"SELECT id FROM "user" WHERE id = ANY($1) AND status = 'active' AND erased_at IS NULL"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Everything `delegate_id` may see right now: its active grants, newest first. Evaluated against the database clock on every call.
pub async fn active_for_delegate(
    pool: &PgPool,
    delegate_id: Uuid,
) -> anyhow::Result<Vec<GrantRow>> {
    let sql = format!("{SELECT} WHERE g.delegate_id = $1 AND {ACTIVE} ORDER BY t.username, g.id");
    Ok(sqlx::query_as(&sql)
        .bind(delegate_id)
        .fetch_all(pool)
        .await?)
}

/// The active grant of `delegate_id` on `target_id`, if any (at most one by the partial unique index).
pub async fn active_grant(
    pool: &PgPool,
    delegate_id: Uuid,
    target_id: Uuid,
) -> anyhow::Result<Option<GrantRow>> {
    let sql = format!("{SELECT} WHERE g.delegate_id = $1 AND g.target_id = $2 AND {ACTIVE}");
    Ok(sqlx::query_as(&sql)
        .bind(delegate_id)
        .bind(target_id)
        .fetch_optional(pool)
        .await?)
}

/// Whether grant `grant_id` is, right now, an active grant of `delegate_id` on `owner_id` carrying `approvals_decide`: the same
/// predicate ([`decider_grant_sql`]) the decision's own UPDATE re-reads. The foreground decision route calls it as the last step before
/// the in-memory hand-off (docs/specs/2026-12-05-v2-delegated-access.md D9); a revoke after it and before the hand-off still wins the race.
pub async fn decider_grant_holds(
    pool: &PgPool,
    grant_id: Uuid,
    delegate_id: Uuid,
    owner_id: Uuid,
) -> anyhow::Result<bool> {
    let sql = format!("SELECT {}", decider_grant_sql("$1", "$2", "$3"));
    Ok(sqlx::query_scalar(&sql)
        .bind(grant_id)
        .bind(delegate_id)
        .bind(owner_id)
        .fetch_one(pool)
        .await?)
}

/// The scopes of every grant `user_id` holds as delegate that is IN FORCE (not revoked, not expired, target not erased), whatever the
/// delegate's own status or integration flag: what logging in as, enabling or un-flagging that user makes usable. The admin escalation
/// guard counts them as part of the user's reach (docs/reviews/2026-12-06-rbac-review-triage.md F1). This is DELIBERATELY wider than the
/// `active` rule (`ACTIVE`, which also needs an enabled, non-integration delegate and an enabled target): a grant that is dormant
/// today is live again when the delegate is enabled or un-flagged or the target is re-enabled, and the guard must count it before that.
pub async fn in_force_scopes_as_delegate(
    pool: &PgPool,
    user_id: Uuid,
) -> anyhow::Result<Vec<Scope>> {
    let names: Vec<String> = sqlx::query_scalar(
        r#"SELECT DISTINCT s FROM access_grant g JOIN "user" t ON t.id = g.target_id, unnest(g.scopes) AS s
           WHERE g.delegate_id = $1 AND g.revoked_at IS NULL AND (g.expires_at IS NULL OR g.expires_at > now())
             AND t.erased_at IS NULL ORDER BY s"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(names.iter().filter_map(|n| Scope::parse(n)).collect())
}

/// Sets the integration flag of user `user_id` (D11). False when no such user or the user is erased (nothing written). A flagged user's existing grants as a delegate stop
/// being active at once (the active rule reads the flag); the rows stay.
pub async fn set_integration(
    pool: &PgPool,
    user_id: Uuid,
    integration: bool,
) -> anyhow::Result<bool> {
    set_integration_as(pool, user_id, integration, None).await
}

/// `set_integration` that, when `actor` is `Some((operator, username))`, writes the detail audit row (verb `admin`, resource
/// `admin:users`, reason `user integration flag set: user=<name> integration=<bool>`, via `admin`) in the same transaction, so the flag
/// never changes without it (docs/reviews/2026-12-06-rbac-review-triage.md F7).
pub async fn set_integration_as(
    pool: &PgPool,
    user_id: Uuid,
    integration: bool,
    actor: Option<(Uuid, &str)>,
) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    let done =
        sqlx::query(r#"UPDATE "user" SET integration = $2 WHERE id = $1 AND erased_at IS NULL"#)
            .bind(user_id)
            .bind(integration)
            .execute(&mut *tx)
            .await?;
    let updated = done.rows_affected() == 1;
    if let (Some((operator, username)), true) = (actor, updated) {
        let reason = crate::audit::scrub_audit_text(
            &format!("user integration flag set: user={username} integration={integration}"),
            1024,
        );
        crate::audit::insert_audit(
            &mut *tx,
            operator,
            "admin",
            "admin:users",
            "allow",
            &reason,
            Some("admin"),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_names_round_trip_and_unknown_names_do_not_parse() {
        for s in ALL_SCOPES {
            assert_eq!(Scope::parse(s.as_str()), Some(s));
        }
        assert_eq!(ALL_SCOPES.len(), 6);
        for bad in [
            "",
            "Approvals_Read",
            "approvals",
            "admin",
            "approvals_read ",
        ] {
            assert_eq!(Scope::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_active_rule_names_the_anonymous_principal_on_both_sides() {
        let anon = format!("<> '{}'", crate::ANONYMOUS_PRINCIPAL);
        assert_eq!(ACTIVE.matches(&anon).count(), 2, "{ACTIVE}");
    }

    #[test]
    fn decide_implies_read_and_nothing_else_is_implied() {
        assert!(covers(&[Scope::ApprovalsDecide], Scope::ApprovalsRead));
        assert!(covers(&[Scope::ApprovalsDecide], Scope::ApprovalsDecide));
        assert!(!covers(&[Scope::ApprovalsRead], Scope::ApprovalsDecide));
        assert!(!covers(&[Scope::ApprovalsDecide], Scope::Activity));
        assert!(!covers(&[], Scope::UsageRead));
        assert!(covers(
            &[Scope::Activity, Scope::UsageRead],
            Scope::UsageRead
        ));
    }
}
