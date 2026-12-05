//! The delegated-access helper (docs/specs/2026-12-05-v2-delegated-access.md D3, D4, D5). Every delegated route asks THIS module what the
//! caller may see of other users; no handler reads `access_grant` itself (the store module is the only code that does).
//!
//! - [`targets`], [`visible`], [`watchers`] and [`can`]: the targets a caller holds an active grant on for a scope, and the grant for one owner.
//! - [`resolve_user`]: the `?user=<username>` parameter of every delegated list route. An unknown username and a username the caller
//!   cannot see answer the SAME 404, so the parameter cannot probe which users exist.
//! - [`require_session`]: the guard every `/v1/delegated/*` handler starts with (D5): a login session, never an API key.
//! - [`user_label`] and [`Target::view`]: the `{id, username, integration}` label every delegated object carries (D4).
//! - [`operator_right`]: the install-wide operator right each scope needs at grant creation (D7).
//!
//! A grant is active under the rule in `kubeclaw_store::access_grant` (not revoked, not expired, delegate enabled and not an integration
//! user, target not erased); the clock is the database's and every call reads afresh.

// `AdminError` is the admin surface's one error type (as in the route modules, which the clippy baseline counts).
#![allow(clippy::result_large_err)]

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use kubeclaw_policy::Verb;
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
            "expires_at": self.expires_at,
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

/// Every grant in which `target` is the target, active and past, newest first, each with its `active` flag:
/// `GET /v1/access-grants/mine`.
pub async fn watchers(pool: &PgPool, target: PrincipalId) -> anyhow::Result<Vec<GrantRow>> {
    access_grant::list_for_target(pool, target.0).await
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
