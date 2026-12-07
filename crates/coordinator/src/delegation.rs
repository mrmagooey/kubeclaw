//! The delegated-access helper (docs/specs/2026-12-05-v2-delegated-access.md D3, D4, D5). Every delegated route asks THIS module what the
//! caller may see of other users; no handler reads `access_grant` itself (the store module is the only code that does).
//!
//! - [`targets`], [`visible`], [`watchers`] and [`can`]: the targets a caller holds an active grant on for a scope, and the grant for one owner.
//! - [`resolve_user`]: the `?user=<username>` parameter of every delegated list route. An unknown username and a username the caller
//!   cannot see answer the SAME 404, so the parameter cannot probe which users exist.
//! - [`require_session`]: the guard every `/v1/delegated/*` handler starts with (D5): a login session, never an API key.
//! - [`user_label`] and [`Target::view`]: the `{id, username, integration}` label every delegated object carries (D4).
//! - [`operator_right`]: the install-wide operator right each scope needs at grant creation (D7).
//! - [`decide_access`], [`decide_access_with`] and [`decidable_with`] (D9, O3): may this delegate decide this approval? The one rule behind
//!   `can_decide`, the arguments a delegate is shown and the decision route: an active `approvals_decide` grant on the approval's
//!   stored owner, AND the delegate's own effective grants (user and groups, no channel ceiling) allow `invoke` on EVERY resource the
//!   gate recorded on the approval (`approval_request.required_resources`: tool or capability tool, agent profile, sandbox, every
//!   credential, every volume class), through the policy crate's own matcher. An approval without the record is not decidable
//!   (fail closed). [`Delegate`] holds the caller's effective grants for one request or batch, read at most once.
//!   The tool-grant half is a policy lookup and is not atomic with the decision's write on either path (a grant change in between is
//!   not seen); the grant half is re-checked inside the parked write's UPDATE and, on the foreground path, immediately before the
//!   in-memory hand-off (see `admin::delegated_decision`).
//! - [`audit_read`] (O6): the audit rows every `/v1/delegated/*` GET writes before it returns data, one per target the response covers.
//! - [`record_argument_delivery`] (D10): the audit row of the first delivery of an approval's arguments to a delegate.
//!
//! A grant is active under the rule in `kubeclaw_store::access_grant` (not revoked, not expired, delegate enabled and not an integration
//! user, target not erased); the clock is the database's and every call reads afresh.

// `AdminError` is the admin surface's one error type (as in the route modules, which the clippy baseline counts).
#![allow(clippy::result_large_err)]

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use kubeclaw_policy::{PolicyEngine, Verb};
use kubeclaw_store::access_grant::{self, GrantRow, Scope};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::admin::access::Authed;
use crate::admin::{AdminError, Credential};

/// A user the caller may see for one scope: the target of an active grant that covers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub id: Uuid,
    pub username: String,
    pub integration: bool,
    pub grant_id: Uuid,
    /// The grant's own scopes (as granted: `approvals_decide` is not expanded to `approvals_read`).
    pub scopes: Vec<Scope>,
    pub expires_at: Option<DateTime<Utc>>,
}

impl Target {
    pub(crate) fn from_grant(g: &GrantRow) -> Target {
        Target {
            id: g.target_id,
            username: g.target_username.clone(),
            integration: g.target_integration,
            grant_id: g.id,
            scopes: g.scope_set(),
            expires_at: g.expires_at,
        }
    }

    /// The `{id, username, integration}` label of this user.
    pub fn label(&self) -> Value {
        user_label(self.id, &self.username, self.integration)
    }

    /// The `GET /v1/delegated/users` item: the label under `user`, the grant and its scopes and expiry.
    pub fn view(&self) -> Value {
        json!({
            "user": self.label(),
            "grant_id": self.grant_id,
            "scopes": self.scopes.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            "expires_at": crate::admin::timefmt::value(self.expires_at),
        })
    }
}

/// The label every delegated object carries as `user` (D4).
pub fn user_label(id: Uuid, username: &str, integration: bool) -> Value {
    json!({ "id": id, "username": username, "integration": integration })
}

/// Every user `caller` holds an active grant on (any scope), ordered by username: `GET /v1/delegated/users`.
pub async fn targets(pool: &PgPool, caller: PrincipalId) -> anyhow::Result<Vec<Target>> {
    let grants = access_grant::active_for_delegate(pool, caller.0).await?;
    Ok(grants.iter().map(Target::from_grant).collect())
}

/// The targets `caller` may see for `scope` (grants whose scopes cover it, [`access_grant::covers`]), ordered by username.
pub async fn visible(
    pool: &PgPool,
    caller: PrincipalId,
    scope: Scope,
) -> anyhow::Result<Vec<Target>> {
    let mut all = targets(pool, caller).await?;
    all.retain(|t| access_grant::covers(&t.scopes, scope));
    Ok(all)
}

/// One page (newest first, `limit` rows after the keyset position `after`) of the grants in which `target` is the target, active and
/// past, each with its `active` flag: `GET /v1/access-grants`.
pub async fn watchers(
    pool: &PgPool,
    target: PrincipalId,
    after: Option<access_grant::After>,
    limit: i64,
) -> anyhow::Result<Vec<GrantRow>> {
    access_grant::list_for_target(pool, target.0, after, limit).await
}

/// The most grants per side [`of_user`] returns.
pub const OF_USER_MAX: i64 = 200;

/// The grants a user holds on each side, newest first, active and past (`active` says which): as delegate, and as target. For the
/// operator's per-user report (`GET /admin/users/:username/effective-permissions`); `truncated` is true when either side has more than
/// [`OF_USER_MAX`] rows (the full list is `GET /admin/access-grants?delegate=` / `?target=`).
pub struct OfUser {
    pub as_delegate: Vec<GrantRow>,
    pub as_target: Vec<GrantRow>,
    pub truncated: bool,
}

pub async fn of_user(pool: &PgPool, user: Uuid) -> anyhow::Result<OfUser> {
    let side = |filter: access_grant::ListFilter| {
        access_grant::list_page(pool, filter, None, OF_USER_MAX + 1)
    };
    let mut as_delegate = side(access_grant::ListFilter {
        delegate: Some(user),
        target: None,
        active: None,
    })
    .await?;
    let mut as_target = side(access_grant::ListFilter {
        delegate: None,
        target: Some(user),
        active: None,
    })
    .await?;
    let max = usize::try_from(OF_USER_MAX).unwrap_or(usize::MAX);
    let truncated = as_delegate.len() > max || as_target.len() > max;
    as_delegate.truncate(max);
    as_target.truncate(max);
    Ok(OfUser {
        as_delegate,
        as_target,
        truncated,
    })
}

/// The active grant of `caller` on `owner` when it covers `scope`; `None` otherwise (no grant, expired, revoked, wrong scope,
/// integration delegate, erased target: all alike).
pub async fn can(
    pool: &PgPool,
    caller: PrincipalId,
    scope: Scope,
    owner: Uuid,
) -> anyhow::Result<Option<GrantRow>> {
    Ok(access_grant::active_grant(pool, caller.0, owner)
        .await?
        .filter(|g| g.covers(scope)))
}

/// What `?user=` selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// The parameter named a visible target.
    One(Target),
    /// The parameter was absent: every visible target (possibly none).
    All(Vec<Target>),
}

impl Selection {
    /// The selected targets: the one named, or all of them.
    pub fn into_targets(self) -> Vec<Target> {
        match self {
            Selection::One(t) => vec![t],
            Selection::All(all) => all,
        }
    }
}

/// The `user` label of each target, by id.
pub fn labels(targets: &[Target]) -> HashMap<Uuid, Value> {
    targets.iter().map(|t| (t.id, t.label())).collect()
}

/// The one 404 for a username that is unknown or not visible to the caller for the scope.
pub fn user_not_found() -> AdminError {
    AdminError::not_found("no such user").with_field("user")
}

/// Pure part of [`resolve_user`]: picks from `visible`, `None` for a username that is not among them.
pub fn select(visible: Vec<Target>, user: Option<&str>) -> Option<Selection> {
    match user {
        None => Some(Selection::All(visible)),
        Some(u) => visible
            .into_iter()
            .find(|t| t.username == u)
            .map(Selection::One),
    }
}

/// Resolves the `?user=<username>` parameter of a delegated route for `scope`: the single permitted target, all visible targets when
/// the parameter is absent, or [`user_not_found`] when the username is unknown OR not visible.
pub async fn resolve_user(
    pool: &PgPool,
    caller: PrincipalId,
    scope: Scope,
    user: Option<&str>,
) -> Result<Selection, AdminError> {
    let all = visible(pool, caller, scope).await.map_err(|e| {
        tracing::error!(error = %e, "delegated access lookup failed");
        AdminError::internal()
    })?;
    select(all, user).ok_or_else(user_not_found)
}

/// The single target `user` names for `scope`: [`user_not_found`] when it is unknown or not visible to the caller.
pub async fn resolve_one(
    pool: &PgPool,
    caller: PrincipalId,
    scope: Scope,
    user: &str,
) -> Result<Target, AdminError> {
    match resolve_user(pool, caller, scope, Some(user)).await? {
        Selection::One(t) => Ok(t),
        Selection::All(_) => Err(user_not_found()),
    }
}

/// The refusal of a credential that is not a login session (D5).
fn session_required() -> AdminError {
    AdminError::forbidden_because(
        "session_required",
        "delegated access needs a login session, not an API key",
    )
}

/// Pure part of [`require_session`]: the credential and principal of a request.
pub(crate) fn check_session(
    principal: PrincipalId,
    credential: &Credential,
) -> Result<PrincipalId, AdminError> {
    if matches!(credential, Credential::ApiKey { .. }) {
        return Err(session_required());
    }
    if principal.0 == kubeclaw_store::ANONYMOUS_PRINCIPAL {
        return Err(AdminError::unauthorized());
    }
    Ok(principal)
}

/// The session-only guard of every `/v1/delegated/*` handler: the caller's principal when the credential is a login session; an API
/// key (any kind) is `403 session_required`, the anonymous principal 401. The same rule `/v1/activity` applies.
pub(crate) fn require_session(authed: &Authed) -> Result<PrincipalId, AdminError> {
    check_session(authed.principal, &authed.credential)
}

/// [`require_session`] as an extractor: listed BEFORE the strict query, path and body extractors, it makes an API-key caller's
/// `403 session_required` (and the anonymous caller's 401) win over any 400 those would answer, so a caller never learns what it got wrong
/// on a route it may not use. Carries the caller's principal.
pub(crate) struct Session(pub PrincipalId);

#[axum::async_trait]
impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Session {
    type Rejection = AdminError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let authed =
            <Authed as axum::extract::FromRequestParts<S>>::from_request_parts(parts, state)
                .await?;
        require_session(&authed).map(Session)
    }
}

/// The approval a decision is asked about, as the rule needs it. `owner` is the STORED owner.
pub struct Subject<'a> {
    pub owner: Uuid,
    /// The `invoke` resources the owner's call needed, as the gate recorded them (O3, `turn::required`); `None` for an approval that
    /// records none (written before migration 0106): no delegate can decide it.
    pub required: Option<&'a [String]>,
}

/// What [`decide_access`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
    /// No active `approvals_decide` grant on the owner (or the caller is the owner): the one 404.
    NoGrant,
    /// The grant exists but the caller's own grants do not cover `invoke` on the tool resources: `403 tool_grant_required`.
    NoToolGrant,
    Allowed(Box<GrantRow>),
}

/// Pure part of the tool check: `invoke` on every one of `resources` through the policy crate's matcher (wildcards and the capability
/// hierarchy). `None` (the resources could not be named) and an empty list are not granted.
pub fn tool_allowed(grants: &kubeclaw_policy::PermissionSet, resources: Option<&[String]>) -> bool {
    resources.is_some_and(|rs| !rs.is_empty() && rs.iter().all(|r| grants.allows(Verb::Invoke, r)))
}

/// The caller of a delegated request, with their effective grants (user and groups, no channel ceiling: the decision is taken on the
/// admin listener, as an owner's API decision is) read AT MOST ONCE, and only when a decide grant makes them matter. One per request, or
/// per snapshot or stream event; never shared across requests.
pub struct Delegate<'a> {
    policy: &'a dyn PolicyEngine,
    pub id: PrincipalId,
    effective: tokio::sync::OnceCell<kubeclaw_policy::PermissionSet>,
}

impl<'a> Delegate<'a> {
    pub fn new(policy: &'a dyn PolicyEngine, id: PrincipalId) -> Self {
        Delegate {
            policy,
            id,
            effective: tokio::sync::OnceCell::new(),
        }
    }

    async fn effective(&self) -> anyhow::Result<&kubeclaw_policy::PermissionSet> {
        self.effective
            .get_or_try_init(|| self.policy.effective_grants(self.id))
            .await
    }
}

/// D9 with the grant already in hand (`grant` is the caller's active grant on the owner, from [`can`] or a list loaded once): the
/// `approvals_decide` scope, then the tool grant. A caller that IS the owner never passes (a grant cannot name its own holder; the
/// guard stays).
pub async fn decide_access_with(
    who: &Delegate<'_>,
    grant: Option<GrantRow>,
    s: &Subject<'_>,
) -> anyhow::Result<Access> {
    let grant = grant.filter(|g| {
        who.id.0 != s.owner && g.target_id == s.owner && g.covers(Scope::ApprovalsDecide)
    });
    let Some(grant) = grant else {
        return Ok(Access::NoGrant);
    };
    Ok(if tool_allowed(who.effective().await?, s.required) {
        Access::Allowed(Box::new(grant))
    } else {
        Access::NoToolGrant
    })
}

/// D9: the grant check on the approval's stored owner (read now), then the tool grant ([`decide_access_with`]).
pub async fn decide_access(
    pool: &PgPool,
    who: &Delegate<'_>,
    s: &Subject<'_>,
) -> anyhow::Result<Access> {
    if who.id.0 == s.owner {
        return Ok(Access::NoGrant);
    }
    let grant = can(pool, who.id, Scope::ApprovalsDecide, s.owner).await?;
    decide_access_with(who, grant, s).await
}

/// `can_decide` with the grant in hand: the grant when `pending` and [`decide_access_with`] allows, else `None`. The read path and the
/// decision path both end in the same rule; this adds only the state rule.
pub async fn decidable_with(
    who: &Delegate<'_>,
    grant: Option<GrantRow>,
    pending: bool,
    s: &Subject<'_>,
) -> anyhow::Result<Option<GrantRow>> {
    if !pending {
        return Ok(None);
    }
    Ok(match decide_access_with(who, grant, s).await? {
        Access::Allowed(g) => Some(*g),
        _ => None,
    })
}

/// Pairs (delegate, approval) whose delivery audit row is known to exist. A cache over the durable check, never the source of truth:
/// a hit only skips the store's own once-per-pair check, a miss always runs it, so the FIRST delivery is never skipped. Bounded
/// (cleared at [`DELIVERED_CAP`]); losing it (a restart) costs one query per pair.
static DELIVERED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<(Uuid, Uuid)>>> =
    std::sync::LazyLock::new(Default::default);
const DELIVERED_CAP: usize = 8192;

fn delivered(key: (Uuid, Uuid)) -> bool {
    DELIVERED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&key)
}

fn remember_delivered(key: (Uuid, Uuid)) {
    let mut set = DELIVERED.lock().unwrap_or_else(|e| e.into_inner());
    if set.len() >= DELIVERED_CAP {
        set.clear();
    }
    set.insert(key);
}

/// D10: makes sure the first delivery of `approval`'s arguments to `delegate` has its `authz_audit` row (principal = the owner, verb
/// `read`, resource `approval:<id>`, via `delegate:<uuid>`, reason naming `grant`). Durable and once per pair (the store checks under an
/// advisory lock; the cache here only skips the query). An `Err` means the row may be missing: the caller must NOT deliver.
pub async fn record_argument_delivery(
    pool: &PgPool,
    owner: Uuid,
    delegate: PrincipalId,
    approval: Uuid,
    grant: Uuid,
) -> anyhow::Result<()> {
    let key = (delegate.0, approval);
    if delivered(key) {
        return Ok(());
    }
    kubeclaw_store::audit::insert_delegate_argument_read(pool, owner, delegate.0, approval, grant)
        .await?;
    remember_delivered(key);
    Ok(())
}

/// The surface of a delegated read, as the audit row's resource names it (`delegated:<surface>`, O6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadSurface {
    Users,
    Usage,
    Approvals,
    Activity,
    Runs,
    Audit,
}

impl ReadSurface {
    pub const fn resource(self) -> &'static str {
        match self {
            ReadSurface::Users => "delegated:users",
            ReadSurface::Usage => "delegated:usage",
            ReadSurface::Approvals => "delegated:approvals",
            ReadSurface::Activity => "delegated:activity",
            ReadSurface::Runs => "delegated:runs",
            ReadSurface::Audit => "delegated:audit",
        }
    }
}

/// O6: the audit rows of one delegated read, written BEFORE any data is returned: one per target whose data the response covers
/// (principal the target, verb `read`, resource `delegated:<surface>`, verdict allow, `via` `delegate:<uuid>`, reason naming the
/// grant), in one statement. Every `/v1/delegated/*` GET handler calls this once per request (a stream once, at open); a source
/// scan in this module's tests pins it. An `Err` is a `500` and the handler returns no data. No targets, no rows.
pub async fn audit_read(
    pool: &PgPool,
    delegate: PrincipalId,
    surface: ReadSurface,
    targets: &[Target],
) -> Result<(), AdminError> {
    let reads: Vec<(Uuid, Uuid)> = targets.iter().map(|t| (t.id, t.grant_id)).collect();
    kubeclaw_store::audit::insert_delegated_reads(pool, delegate.0, surface.resource(), &reads)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, surface = surface.resource(), "writing the delegated read audit row failed; nothing is returned");
            AdminError::internal()
        })
}

/// The install-wide operator right a grant of `scope` needs at creation (D7): `(verb, admin resource)`. `approvals_decide` maps to
/// the strongest approvals right, deliberately.
pub fn operator_right(scope: Scope) -> (Verb, &'static str) {
    match scope {
        Scope::ApprovalsRead => (Verb::Read, "admin:approvals"),
        Scope::ApprovalsDecide => (Verb::Admin, "admin:approvals"),
        Scope::Activity => (Verb::Read, "admin:turns"),
        Scope::RunsRead => (Verb::Read, "admin:agent_runs"),
        Scope::UsageRead => (Verb::Read, "admin:usage"),
        Scope::AuditRead => (Verb::Read, "admin:audit"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_store::access_grant::ALL_SCOPES;

    fn target(name: &str) -> Target {
        Target {
            id: Uuid::new_v4(),
            username: name.into(),
            integration: name.starts_with("bot"),
            grant_id: Uuid::new_v4(),
            scopes: vec![Scope::UsageRead],
            expires_at: None,
        }
    }

    #[test]
    fn select_without_a_user_is_every_target_and_with_a_user_only_that_one() {
        let v = vec![target("ann"), target("bob")];
        assert_eq!(select(v.clone(), None), Some(Selection::All(v.clone())));
        assert_eq!(
            select(v.clone(), Some("bob")),
            Some(Selection::One(v[1].clone()))
        );
        assert_eq!(select(vec![], None), Some(Selection::All(vec![])));
    }

    #[test]
    fn an_unknown_and_an_invisible_username_select_nothing_alike() {
        let v = vec![target("ann")];
        assert_eq!(select(v.clone(), Some("nobody")), None);
        assert_eq!(
            select(v.clone(), Some("Ann")),
            None,
            "usernames match exactly"
        );
        assert_eq!(select(vec![], Some("ann")), None);
    }

    #[test]
    fn the_label_and_view_carry_id_username_and_integration() {
        let t = target("bot-x");
        assert_eq!(
            t.label(),
            json!({"id": t.id, "username": "bot-x", "integration": true})
        );
        let v = t.view();
        assert_eq!(v["user"], t.label());
        assert_eq!(v["scopes"], json!(["usage_read"]));
        assert_eq!(v["grant_id"], json!(t.grant_id));
        assert!(v["expires_at"].is_null());
    }

    #[test]
    fn every_scope_maps_to_an_admin_resource_and_decide_needs_admin() {
        for s in ALL_SCOPES {
            let (verb, res) = operator_right(s);
            assert!(
                res.strip_prefix("admin:")
                    .is_some_and(|r| crate::admin::grants::ADMIN_RESOURCES.contains(&r)),
                "{s:?}"
            );
            assert_eq!(verb == Verb::Admin, s == Scope::ApprovalsDecide, "{s:?}");
        }
        assert_eq!(
            operator_right(Scope::UsageRead),
            (Verb::Read, "admin:usage")
        );
    }

    fn grants(list: &[(Verb, &str)]) -> kubeclaw_policy::PermissionSet {
        kubeclaw_policy::PermissionSet(
            list.iter()
                .map(|(verb, r)| kubeclaw_policy::Grant {
                    verb: *verb,
                    resource: kubeclaw_policy::ResourceRef((*r).into()),
                })
                .collect(),
        )
    }

    fn res(list: &[&str]) -> Option<Vec<String>> {
        Some(list.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn an_agent_start_needs_both_the_tool_and_the_profile_grant() {
        let both = res(&["tool:kubeclaw/run_agent", "agent:p"]);
        let tool_only = grants(&[(Verb::Invoke, "tool:kubeclaw/run_agent")]);
        let agent_only = grants(&[(Verb::Invoke, "agent:p")]);
        let all = grants(&[(Verb::Invoke, "tool:*"), (Verb::Invoke, "agent:p")]);
        assert!(
            !tool_allowed(&tool_only, both.as_deref()),
            "the profile grant is missing"
        );
        assert!(
            !tool_allowed(&agent_only, both.as_deref()),
            "the tool grant is missing"
        );
        assert!(tool_allowed(&all, both.as_deref()));
        assert!(!tool_allowed(
            &grants(&[(Verb::Invoke, "tool:*"), (Verb::Invoke, "agent:other")]),
            both.as_deref()
        ));
        assert!(
            !tool_allowed(&all, Some(&[])),
            "no resource named is not granted"
        );
    }

    #[test]
    fn a_delegate_needs_every_recorded_resource_one_missing_of_each_kind_fails() {
        let all = [
            "tool:mail",
            "capability:mail/send",
            "agent:p",
            "sandbox:py",
            "credential:smtp",
            "volume:scratch",
        ];
        let required = res(&all);
        let full: Vec<(Verb, &str)> = all.iter().map(|r| (Verb::Invoke, *r)).collect();
        assert!(tool_allowed(&grants(&full), required.as_deref()));
        for missing in all {
            let held: Vec<(Verb, &str)> = full
                .iter()
                .copied()
                .filter(|(_, r)| *r != missing)
                .collect();
            assert!(
                !tool_allowed(&grants(&held), required.as_deref()),
                "without {missing}"
            );
        }
        assert!(
            tool_allowed(
                &grants(&[(Verb::Invoke, "tool:*"), (Verb::Invoke, "credential:*")]),
                res(&["tool:mail", "credential:smtp"]).as_deref()
            ),
            "wildcards"
        );
    }

    #[test]
    fn an_absent_or_empty_record_fails_closed() {
        let everything = grants(&[(Verb::Invoke, "tool:*"), (Verb::Invoke, "credential:*")]);
        assert!(!tool_allowed(&everything, None));
        assert!(!tool_allowed(&everything, Some(&[])));
    }

    #[test]
    fn the_tool_grant_uses_the_policy_matcher_wildcards_and_hierarchy_included() {
        let cap = res(&["capability:mail/send"]);
        let cap = cap.as_deref();
        assert!(!tool_allowed(&grants(&[]), cap));
        assert!(
            !tool_allowed(&grants(&[(Verb::Invoke, "capability:mail/send")]), None),
            "no resource, no grant"
        );
        assert!(
            tool_allowed(&grants(&[(Verb::Invoke, "capability:mail/send")]), cap),
            "exact"
        );
        assert!(
            tool_allowed(&grants(&[(Verb::Invoke, "capability:mail")]), cap),
            "capability level covers its tools"
        );
        assert!(
            tool_allowed(&grants(&[(Verb::Invoke, "capability:*")]), cap),
            "wildcard"
        );
        assert!(
            !tool_allowed(&grants(&[(Verb::Invoke, "capability:mail/read")]), cap),
            "another tool"
        );
        assert!(
            !tool_allowed(&grants(&[(Verb::Invoke, "tool:*")]), cap),
            "kinds never cross"
        );
        assert!(
            !tool_allowed(&grants(&[(Verb::Read, "capability:mail")]), cap),
            "verbs are independent"
        );
        assert!(
            !tool_allowed(&grants(&[(Verb::Admin, "capability:mail")]), cap),
            "admin does not imply invoke"
        );
        assert!(tool_allowed(
            &grants(&[(Verb::Invoke, "tool:*")]),
            res(&["tool:kubeclaw/web_fetch"]).as_deref()
        ));
    }

    #[test]
    fn only_a_session_passes_the_guard() {
        let p = PrincipalId(Uuid::new_v4());
        assert_eq!(check_session(p, &Credential::Session).unwrap(), p);
        let key = Credential::ApiKey {
            approvals: true,
            key_id: Uuid::new_v4(),
            scope_of: None,
        };
        let e = check_session(p, &key).unwrap_err();
        assert_eq!(
            (e.status.as_u16(), e.code.as_str()),
            (403, "session_required")
        );
        let anon = PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL);
        assert_eq!(
            check_session(anon, &Credential::Session)
                .unwrap_err()
                .status
                .as_u16(),
            401
        );
    }
}
