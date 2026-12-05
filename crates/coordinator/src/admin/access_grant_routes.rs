//! Operator routes of delegated access (docs/specs/2026-12-05-v2-delegated-access.md section 3, D7, D8, D12):
//! `GET|POST /admin/access-grants` and `DELETE /admin/access-grants/:id`.
//!
//! A create needs `admin admin:access_grants` (the route's access class) AND, per requested scope, the install-wide operator right of
//! [`crate::delegation::operator_right`] in the caller's own effective grants (a superuser holds them all). The check runs before any
//! user lookup, so a caller without the right learns nothing about which usernames exist. Order: body shape and scopes (400), rights
//! (403 `scope_not_held`, naming the scope and the missing `required_permission`; logged and audited as an escalation refusal), expiry
//! (400), users (404), the store (400 refusal code, 409 `grant_exists`).
//!
//! Every create and revoke writes one detail `authz_audit` row (verb `admin`, resource `admin:access_grants`, verdict allow) naming the
//! grant id, delegate, target and scopes, next to the coarse allow row the access middleware's route authorization already writes.
//! The detail row is written by the store in the transaction of the change (D8).

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use kubeclaw_policy::PermissionSet;
use kubeclaw_store::access_grant::{self, CreateOutcome, GrantRow, ListFilter, NewGrant, Scope};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::access::{Access, AdminRoutes, Authed};
use super::error::AdminError;
use super::escalation::verb_str;
use super::pagination::{AdminQuery, Page};
use super::{AdminJson, AdminState};
use crate::delegation::{operator_right, user_label};

const RESOURCE: &str = "admin:access_grants";

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/admin/access-grants", list_route, Access::read(RESOURCE))
        .post(
            "/admin/access-grants",
            create_route,
            Access::admin(RESOURCE),
        )
        .delete(
            "/admin/access-grants/:id",
            revoke_route,
            Access::admin(RESOURCE),
        )
}

fn internal(what: &str, e: impl std::fmt::Display) -> AdminError {
    tracing::error!(error = %e, "access grant {what} failed");
    AdminError::internal()
}

/// The operator view of a grant; `active` (from the store) is whether it gives the delegate access now (the store's active rule).
pub(crate) fn view(g: &GrantRow) -> Value {
    json!({
        "id": g.id,
        "delegate": user_label(g.delegate_id, &g.delegate_username, g.delegate_integration),
        "target": user_label(g.target_id, &g.target_username, g.target_integration),
        "scopes": g.scopes,
        "reason": g.reason,
        "granted_by": {"id": g.granted_by, "username": g.granted_by_username},
        "created_at": g.created_at,
        "expires_at": g.expires_at,
        "revoked_at": g.revoked_at,
        "active": g.active,
    })
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /admin/access-grants

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListQuery {
    delegate: Option<String>,
    target: Option<String>,
    active: Option<bool>,
    grantor_qualifies: Option<bool>,
}

/// O4 (pure): whether a creator holding `held` could still create a grant of `scopes`: `admin admin:access_grants` and the operator
/// right of every scope (D7). A superuser's set covers them all.
pub(crate) fn grantor_holds(held: &PermissionSet, scopes: &[Scope]) -> bool {
    held.allows(kubeclaw_policy::Verb::Admin, RESOURCE)
        && scopes.iter().all(|s| {
            let (verb, resource) = operator_right(*s);
            held.allows(verb, resource)
        })
}

/// `grantor_qualifies` of each grant, read now: the creator is an enabled user who still holds the rights to create it. One policy
/// lookup per distinct creator.
async fn grantor_flags(state: &AdminState, grants: &[GrantRow]) -> Result<Vec<bool>, AdminError> {
    let mut ids: Vec<Uuid> = grants.iter().map(|g| g.granted_by).collect();
    ids.sort_unstable();
    ids.dedup();
    let enabled = access_grant::enabled_users(&state.pool, &ids)
        .await
        .map_err(|e| internal("grantor lookup", e))?;
    let mut held: std::collections::HashMap<Uuid, PermissionSet> = std::collections::HashMap::new();
    for id in ids.iter().filter(|i| enabled.contains(i)) {
        let set = state
            .policy
            .effective_grants(PrincipalId(*id))
            .await
            .map_err(|e| internal("grant lookup", e))?;
        held.insert(*id, set);
    }
    Ok(grants
        .iter()
        .map(|g| {
            held.get(&g.granted_by)
                .is_some_and(|set| grantor_holds(set, &g.scope_set()))
        })
        .collect())
}

/// The user id of an optional username filter; an unknown name is a 404 naming `field`.
async fn user_filter(
    state: &AdminState,
    name: Option<&str>,
    field: &str,
) -> Result<Option<Uuid>, AdminError> {
    let Some(name) = name else { return Ok(None) };
    match kubeclaw_store::rbac::user_id_by_username(&state.pool, name).await {
        Ok(Some(id)) => Ok(Some(id)),
        Ok(None) => Err(AdminError::not_found(format!("no user named `{name}`")).with_field(field)),
        Err(e) => Err(internal("user lookup", e)),
    }
}

/// `GET /admin/access-grants?delegate=&target=&active=&grantor_qualifies=`: newest first, at most 500; `active=true` only grants in force now,
/// `active=false` only the others (revoked, expired, or of a user who no longer qualifies); absent: all. Each item carries
/// `grantor_qualifies` (O4: the creator is enabled and still holds the rights to create it; the grant stays active either way), also a filter.
async fn list_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminQuery(q): AdminQuery<ListQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    let delegate = user_filter(&state, q.delegate.as_deref(), "delegate").await?;
    let target = user_filter(&state, q.target.as_deref(), "target").await?;
    let filter = ListFilter {
        delegate,
        target,
        active: q.active,
    };
    let grants = access_grant::list(&state.pool, filter)
        .await
        .map_err(|e| internal("list", e))?;
    let flags = grantor_flags(&state, &grants).await?;
    let want = q.grantor_qualifies;
    let items = grants
        .iter()
        .zip(flags)
        .filter(|(_, q)| want.is_none_or(|w| w == *q))
        .map(|(g, q)| {
            let mut v = view(g);
            v["grantor_qualifies"] = json!(q);
            v
        })
        .collect();
    Ok(Json(Page {
        items,
        next_cursor: None,
    }))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// POST /admin/access-grants

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateRequest {
    delegate: String,
    target: String,
    scopes: Vec<String>,
    reason: String,
    expires_at: Option<DateTime<Utc>>,
}

/// Parses the requested scope names; the first unknown one is `400 unknown_scope`. An empty list is `400 no_scopes`.
fn parse_scopes(names: &[String]) -> Result<Vec<Scope>, AdminError> {
    if names.is_empty() {
        return Err(
            AdminError::bad_request("no_scopes", "a grant needs at least one scope")
                .with_field("scopes"),
        );
    }
    names
        .iter()
        .map(|n| {
            Scope::parse(n).ok_or_else(|| {
                AdminError::bad_request(
                    "unknown_scope",
                    format!("{n:?} is not a scope of delegated access"),
                )
                .with_field("scopes")
            })
        })
        .collect()
}

/// D7: the first scope whose install-wide operator right the caller lacks, as `403 scope_not_held`.
async fn require_operator_rights(
    state: &AdminState,
    caller: PrincipalId,
    scopes: &[Scope],
) -> Result<(), AdminError> {
    let held: PermissionSet = state
        .policy
        .effective_grants(caller)
        .await
        .map_err(|e| internal("grant lookup", e))?;
    for s in scopes {
        let (verb, resource) = operator_right(*s);
        if !held.allows(verb, resource) {
            // N2 (docs/reviews/2026-12-06-rbac-review-triage.md): an escalation attempt like a refused role PUT: logged and audited.
            let missing = super::escalation::NotDominated {
                missing_grant: format!("{} {resource}", verb_str(verb)),
            };
            let action = format!("create_grant scope={}", s.as_str());
            super::escalation::log_refusal(
                &state.pool,
                caller,
                "admin",
                "access_grants",
                &action,
                &missing,
            )
            .await;
            let mut e = AdminError::forbidden(resource, verb);
            e.code = "scope_not_held".into();
            e.message = format!(
                "the scope `{}` needs the `{} {resource}` permission, which you do not hold",
                s.as_str(),
                verb_str(verb)
            );
            e.field = Some("scopes".into());
            return Err(e);
        }
    }
    Ok(())
}

/// D12 (pure): the expiry a new grant gets. An expiry not after `now` is `expiry_in_past`. With a maximum, none becomes now + max and
/// a later one is `expiry_too_long`; without, it is stored as given.
pub(crate) fn effective_expiry(
    requested: Option<DateTime<Utc>>,
    max_ttl_secs: Option<u64>,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, &'static str> {
    if requested.is_some_and(|e| e <= now) {
        return Err("expiry_in_past");
    }
    let Some(max) = max_ttl_secs else {
        return Ok(requested);
    };
    let limit = now + Duration::seconds(i64::try_from(max).unwrap_or(i64::MAX / 1000));
    match requested {
        None => Ok(Some(limit)),
        Some(e) if e > limit => Err("expiry_too_long"),
        some => Ok(some),
    }
}

fn expiry_error(code: &'static str, max: Option<u64>) -> AdminError {
    let msg = match max {
        Some(m) if code == "expiry_too_long" => {
            format!("a grant may last at most {m} seconds on this install")
        }
        _ => "`expires_at` must be in the future".to_string(),
    };
    AdminError::bad_request(code, msg).with_field("expires_at")
}

async fn named_user(state: &AdminState, name: &str, field: &str) -> Result<Uuid, AdminError> {
    user_filter(state, Some(name), field)
        .await?
        .ok_or_else(AdminError::internal)
}

/// `POST /admin/access-grants`: creates a grant and answers 201 with its view.
async fn create_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminJson(body): AdminJson<CreateRequest>,
) -> Result<(StatusCode, Json<Value>), AdminError> {
    let scopes = parse_scopes(&body.scopes)?;
    require_operator_rights(&state, principal, &scopes).await?;
    // N5 (docs/reviews/2026-12-06-rbac-review-triage.md): the database clock, the one every later expiry comparison uses.
    let now = kubeclaw_store::db::now(&state.pool)
        .await
        .map_err(|e| internal("clock", e))?;
    let expires_at = effective_expiry(body.expires_at, state.access_grant_max_ttl_secs, now)
        .map_err(|c| expiry_error(c, state.access_grant_max_ttl_secs))?;
    let delegate_id = named_user(&state, &body.delegate, "delegate").await?;
    let target_id = named_user(&state, &body.target, "target").await?;
    let new = NewGrant {
        delegate_id,
        target_id,
        scopes,
        granted_by: principal.0,
        reason: body.reason,
        expires_at,
    };
    match access_grant::create(&state.pool, &new)
        .await
        .map_err(|e| internal("create", e))?
    {
        CreateOutcome::Created(g) => Ok((StatusCode::CREATED, Json(view(&g)))),
        CreateOutcome::Exists => Err(AdminError::conflict(
            "grant_exists",
            "an active grant for this delegate and target exists; revoke it first",
        )),
        CreateOutcome::Refused(r) => Err(AdminError::bad_request(
            r.code(),
            format!("the grant was refused: {}", r.code()),
        )),
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// DELETE /admin/access-grants/:id

/// `DELETE /admin/access-grants/:id`: revokes the grant (the row stays as history). 404 for an unknown or already revoked id.
async fn revoke_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    Path(id): Path<String>,
) -> Result<StatusCode, AdminError> {
    let not_found = || AdminError::not_found("no such active access grant");
    let id: Uuid = id.parse().map_err(|_| not_found())?;
    access_grant::revoke(&state.pool, id, principal.0)
        .await
        .map_err(|e| internal("revoke", e))?
        .ok_or_else(not_found)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        "2026-12-05T12:00:00Z".parse().unwrap()
    }

    #[test]
    fn without_a_maximum_the_expiry_is_as_requested() {
        let later = now() + Duration::days(900);
        assert_eq!(effective_expiry(None, None, now()), Ok(None));
        assert_eq!(effective_expiry(Some(later), None, now()), Ok(Some(later)));
    }

    #[test]
    fn an_expiry_not_after_now_is_refused_with_or_without_a_maximum() {
        for max in [None, Some(3600)] {
            assert_eq!(
                effective_expiry(Some(now()), max, now()),
                Err("expiry_in_past")
            );
            assert_eq!(
                effective_expiry(Some(now() - Duration::hours(1)), max, now()),
                Err("expiry_in_past")
            );
        }
    }

    #[test]
    fn with_a_maximum_a_missing_expiry_becomes_now_plus_max_and_a_longer_one_is_refused() {
        let limit = now() + Duration::seconds(3600);
        assert_eq!(effective_expiry(None, Some(3600), now()), Ok(Some(limit)));
        assert_eq!(
            effective_expiry(Some(limit), Some(3600), now()),
            Ok(Some(limit))
        );
        let shorter = now() + Duration::seconds(60);
        assert_eq!(
            effective_expiry(Some(shorter), Some(3600), now()),
            Ok(Some(shorter))
        );
        assert_eq!(
            effective_expiry(Some(limit + Duration::seconds(1)), Some(3600), now()),
            Err("expiry_too_long")
        );
    }

    #[test]
    fn scope_names_parse_and_the_first_unknown_one_is_named() {
        let ok = parse_scopes(&["usage_read".into(), "activity".into()]).unwrap();
        assert_eq!(ok, vec![Scope::UsageRead, Scope::Activity]);
        let e = parse_scopes(&["usage_read".into(), "everything".into()]).unwrap_err();
        assert_eq!(e.code, "unknown_scope");
        assert!(e.message.contains("everything"));
        assert_eq!(parse_scopes(&[]).unwrap_err().code, "no_scopes");
    }
}
