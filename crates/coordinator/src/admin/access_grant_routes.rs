//! Operator routes of delegated access (docs/specs/2026-12-05-v2-delegated-access.md section 3, D7, D8, D12):
//! `GET|POST /admin/access-grants` and `DELETE /admin/access-grants/:id`, brought to the API conventions (docs/specs/2026-12-06-v2-api-consistency.md
//! section 3): strict query and body, the `{items, next_cursor}` list with keyset paging, one user reference, `created_at`, one
//! timestamp format, a specific code and message per refusal, `204` for a revoke of an already revoked grant (`404` only for an id that
//! never existed, `400 invalid_id` for one that is not a UUID).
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

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use kubeclaw_policy::PermissionSet;
use kubeclaw_store::access_grant::{
    self, CreateOutcome, GrantRow, ListFilter, NewGrant, Refusal, Scope,
};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::access::{Access, AdminRoutes, Authed};
use super::error::AdminError;
use super::escalation::verb_str;
use super::pagination::{encode_cursor, parse_ts_id, ts_id_key, Page};
use super::strict::{strict_page, AdminPath, NoParams, StrictJson, StrictPage, StrictQuery};
use super::timefmt;
use super::AdminState;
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

/// The grant as every route that shows one renders its common keys (`active` is whether it gives the delegate access now, the store's
/// rule). The operator view adds `grantor_qualifies` ([`view`]); the target's own view ([`own_view`]) omits `target`, `granted_by` and
/// `grantor_qualifies`, and renames nothing.
fn base(g: &GrantRow) -> serde_json::Map<String, Value> {
    let Value::Object(m) = json!({
        "id": g.id,
        "delegate": user_label(g.delegate_id, &g.delegate_username, g.delegate_integration),
        "target": user_label(g.target_id, &g.target_username, g.target_integration),
        "scopes": g.scopes,
        "reason": g.reason,
        "granted_by": user_label(g.granted_by, &g.granted_by_username, g.granted_by_integration),
        "created_at": timefmt::rfc3339(g.created_at),
        "expires_at": timefmt::value(g.expires_at),
        "revoked_at": timefmt::value(g.revoked_at),
        "active": g.active,
    }) else {
        unreachable!("an object literal")
    };
    m
}

/// The operator view of a grant; `grantor_qualifies` is O4 (the creator is enabled and still holds the rights to create it).
pub(crate) fn view(g: &GrantRow, grantor_qualifies: bool) -> Value {
    let mut m = base(g);
    m.insert("grantor_qualifies".into(), json!(grantor_qualifies));
    Value::Object(m)
}

/// The view of a grant its target gets (`GET /v1/access-grants`): the operator view without `target`, `granted_by` and
/// `grantor_qualifies`.
pub(crate) fn own_view(g: &GrantRow) -> Value {
    let mut m = base(g);
    for k in ["target", "granted_by"] {
        m.remove(k);
    }
    Value::Object(m)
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
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListQuery);

/// O4 (pure): whether a creator holding `held` could still create a grant of `scopes`: `admin admin:access_grants` and the operator
/// right of every scope (D7). A superuser's set covers them all.
pub(crate) fn grantor_holds(held: &PermissionSet, scopes: &[Scope]) -> bool {
    held.allows(kubeclaw_policy::Verb::Admin, RESOURCE)
        && scopes.iter().all(|s| {
            let (verb, resource) = operator_right(*s);
            held.allows(verb, resource)
        })
}

/// `grantor_qualifies` of grants, read now: the creator is an enabled user who still holds the rights to create it. One policy
/// lookup per distinct creator for the whole request: `held` is the cache (`None`: the creator is disabled or erased) that every batch
/// of [`fill`] shares; the flag itself is pure over the creator's set and the grant's scopes.
#[derive(Default)]
pub(crate) struct Qualifier {
    held: std::collections::HashMap<Uuid, Option<PermissionSet>>,
}

impl Qualifier {
    pub(crate) async fn flags(
        &mut self,
        state: &AdminState,
        grants: &[GrantRow],
    ) -> Result<Vec<bool>, AdminError> {
        let mut ids: Vec<Uuid> = grants
            .iter()
            .map(|g| g.granted_by)
            .filter(|i| !self.held.contains_key(i))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        if !ids.is_empty() {
            let enabled = access_grant::enabled_users(&state.pool, &ids)
                .await
                .map_err(|e| internal("grantor lookup", e))?;
            for id in ids {
                let set = if enabled.contains(&id) {
                    Some(
                        state
                            .policy
                            .effective_grants(PrincipalId(id))
                            .await
                            .map_err(|e| internal("grant lookup", e))?,
                    )
                } else {
                    None
                };
                self.held.insert(id, set);
            }
        }
        Ok(grants
            .iter()
            .map(|g| {
                self.held
                    .get(&g.granted_by)
                    .and_then(Option::as_ref)
                    .is_some_and(|set| grantor_holds(set, &g.scope_set()))
            })
            .collect())
    }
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
        Ok(None) => Err(not_found_user(name, field)),
        Err(e) => Err(internal("user lookup", e)),
    }
}

/// The most batches one request scans for the `grantor_qualifies` filter.
const MAX_FILL_BATCHES: usize = 20;

/// One page of the filtered list: the rows and the cursor key to continue from (`None`: the end).
struct Filled {
    rows: Vec<(GrantRow, bool)>,
    next: Option<Vec<String>>,
}

/// Reads grants after `after` until `limit + 1` of them pass the `grantor_qualifies` filter, the data ends, or [`MAX_FILL_BATCHES`]
/// batches were scanned (the flag is computed per row at read time, so it cannot be applied in SQL). At the cap the rows found so far
/// are returned (possibly none) with a cursor at the last row SCANNED, so a client that follows `next_cursor` loses nothing.
async fn fill(
    state: &AdminState,
    filter: ListFilter,
    mut after: Option<access_grant::After>,
    limit: i64,
    want: Option<bool>,
) -> Result<Filled, AdminError> {
    let mut out: Vec<(GrantRow, bool)> = Vec::new();
    let mut qualifier = Qualifier::default();
    for _ in 0..MAX_FILL_BATCHES {
        let batch = access_grant::list_page(&state.pool, filter, after, limit + 1)
            .await
            .map_err(|e| internal("list", e))?;
        let exhausted = (batch.len() as i64) < limit + 1;
        after = batch.last().map(|g| (g.created_at, g.id)).or(after);
        let flags = qualifier.flags(state, &batch).await?;
        out.extend(
            batch
                .into_iter()
                .zip(flags)
                .filter(|(_, q)| want.is_none_or(|w| w == *q)),
        );
        if out.len() as i64 > limit {
            out.truncate(limit as usize);
            let next = out.last().map(|(g, _)| ts_id_key(g.created_at, g.id));
            return Ok(Filled { rows: out, next });
        }
        if exhausted {
            return Ok(Filled {
                rows: out,
                next: None,
            });
        }
    }
    Ok(Filled {
        rows: out,
        next: after.map(|(t, id)| ts_id_key(t, id)),
    })
}

/// `GET /admin/access-grants?delegate=&target=&active=&grantor_qualifies=&limit=&cursor=`: newest first (keyset on `created_at`, `id`);
/// `active=true` only grants in force now, `active=false` only the others (revoked, expired, or of a user who no longer qualifies);
/// absent: all. Each item carries `grantor_qualifies` (O4: the creator is enabled and still holds the rights to create it; the grant
/// stays active either way), also a filter; a page filtered by it may be shorter than `limit` (even empty) while `next_cursor` is set:
/// follow it until it is null. An unknown username in `delegate` or `target` is `404` with that field.
async fn list_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ListQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    let page = q.page().resolve()?;
    let after = parse_ts_id(&page.after)?;
    let filter = ListFilter {
        delegate: user_filter(&state, q.delegate.as_deref(), "delegate").await?,
        target: user_filter(&state, q.target.as_deref(), "target").await?,
        active: q.active,
    };
    let filled = fill(&state, filter, after, page.limit, q.grantor_qualifies).await?;
    Ok(Json(Page {
        items: filled.rows.iter().map(|(g, q)| view(g, *q)).collect(),
        next_cursor: filled.next.map(|k| encode_cursor(&k)),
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
                    "an entry of `scopes` is not a scope of delegated access",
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
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<CreateRequest>,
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
        CreateOutcome::Created(g) => {
            let flags = Qualifier::default()
                .flags(&state, std::slice::from_ref(&*g))
                .await?;
            Ok((StatusCode::CREATED, Json(view(&g, flags[0]))))
        }
        CreateOutcome::Exists => Err(AdminError::conflict(
            "grant_exists",
            "an active grant for this delegate and target exists; revoke it first",
        )),
        CreateOutcome::Refused(r) => {
            Err(refusal_for(&state, principal, &body.delegate, &body.target, r).await?)
        }
    }
}

/// [`refusal_error`] for a caller of the create route. Whether a username exists is the user directory's to tell (`read admin:users`):
/// a caller without it gets the same `404 not_found` (with the field) for a user that is unavailable (disabled, pending, erased) as for
/// one that does not exist, so the create route is no oracle for either. A caller who holds it keeps the precise `409 *_unavailable`.
async fn refusal_for(
    state: &AdminState,
    caller: PrincipalId,
    delegate: &str,
    target: &str,
    r: Refusal,
) -> Result<AdminError, AdminError> {
    let (name, field) = match r {
        Refusal::DelegateUnavailable => (delegate, "delegate"),
        Refusal::TargetUnavailable => (target, "target"),
        other => return Ok(refusal_error(other)),
    };
    let held = state
        .policy
        .effective_grants(caller)
        .await
        .map_err(|e| internal("grant lookup", e))?;
    if held.allows(kubeclaw_policy::Verb::Read, "admin:users") {
        return Ok(refusal_error(r));
    }
    Ok(not_found_user(name, field))
}

/// The one answer for a username the caller may not tell apart: no such user.
fn not_found_user(_name: &str, field: &str) -> AdminError {
    AdminError::not_found("no such user").with_field(field)
}

/// The error of a store refusal: its own code, one status per code, a message that says what to change, and the field at fault.
pub(crate) fn refusal_error(r: Refusal) -> AdminError {
    let bad = |code: &'static str, field: &'static str, message: &'static str| {
        AdminError::bad_request(code, message).with_field(field)
    };
    match r {
        Refusal::SameUser => bad(
            "same_user",
            "target",
            "the delegate and the target are the same user",
        ),
        Refusal::GrantorIsDelegate => bad(
            "grantor_is_delegate",
            "delegate",
            "you cannot grant yourself access to another user's data; ask another operator",
        ),
        Refusal::NoScopes => bad("no_scopes", "scopes", "a grant needs at least one scope"),
        Refusal::EmptyReason => bad("empty_reason", "reason", "a grant needs a reason"),
        Refusal::DelegateIsIntegration => bad(
            "delegate_is_integration",
            "delegate",
            "an integration user cannot be a delegate",
        ),
        Refusal::DelegateUnavailable => AdminError::conflict(
            "delegate_unavailable",
            "the delegate is disabled, erased or not a person; enable the user or pick another",
        )
        .with_field("delegate"),
        Refusal::TargetUnavailable => AdminError::conflict(
            "target_unavailable",
            "the target is disabled, erased or not a person; enable the user or pick another",
        )
        .with_field("target"),
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// DELETE /admin/access-grants/:id

/// `DELETE /admin/access-grants/:id`: revokes the grant (the row stays as history). `204`, also when it was already revoked (repeating a
/// delete is `204`); `404` for an id that never existed, `400 invalid_id` for one that is not a UUID.
async fn revoke_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let revoked = access_grant::revoke(&state.pool, id, principal.0)
        .await
        .map_err(|e| internal("revoke", e))?;
    if revoked.is_none() {
        let exists = access_grant::get(&state.pool, id)
            .await
            .map_err(|e| internal("lookup", e))?;
        if exists.is_none() {
            return Err(AdminError::not_found("no such access grant").with_field("id"));
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let create = obj_opt(
        vec![
            ("delegate", string()),
            ("target", string()),
            ("scopes", array(r("Scope"))),
            ("reason", string()),
        ],
        vec![("expires_at", nullable(string()))],
    );
    vec![
        doc(
            "GET",
            "/admin/access-grants",
            "List access grants, newest first (a page may be short while `next_cursor` is set).",
            "access-grants",
        )
        .paged()
        .query(
            "delegate",
            string(),
            "Only grants of this delegate (username).",
        )
        .query(
            "target",
            string(),
            "Only grants onto this target (username).",
        )
        .query(
            "active",
            boolean(),
            "Only grants in force now (true) or only the others (false).",
        )
        .query(
            "grantor_qualifies",
            boolean(),
            "Only grants whose creator still qualifies (true) or no longer does (false).",
        )
        .ok(200, page(r("AccessGrant"))),
        doc(
            "POST",
            "/admin/access-grants",
            "Create an access grant.",
            "access-grants",
        )
        .body(create)
        .ok(201, r("AccessGrant"))
        .errors(&[
            "no_scopes",
            "unknown_scope",
            "scope_not_held",
            "empty_reason",
            "expiry_in_past",
            "expiry_too_long",
            "same_user",
            "grantor_is_delegate",
            "delegate_is_integration",
            "delegate_unavailable",
            "target_unavailable",
            "grant_exists",
        ]),
        doc(
            "DELETE",
            "/admin/access-grants/:id",
            "Revoke an access grant (repeatable; the row stays as history).",
            "access-grants",
        )
        .no_content(204),
    ]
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
        assert_eq!(e.field.as_deref(), Some("scopes"));
        assert!(
            !e.message.contains("everything"),
            "a value never appears in a message"
        );
        assert_eq!(parse_scopes(&[]).unwrap_err().code, "no_scopes");
    }
}
