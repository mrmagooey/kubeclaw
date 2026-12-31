//! Who can see a user, answered completely (API programme cycle F follow-up; docs/specs/2026-12-06-v2-api-consistency.md O9):
//! `GET /admin/users/:username/watchers[?all=true]`, a REPORT, not a collection.
//!
//! ```text
//! {"user": <user ref>,
//!  "delegates": [<access grant objects, as GET /admin/access-grants shows them>] | null,
//!  "operators": [{"user": <user ref>, "via": [{"role", "subject_kind", "group"}], "sees": ["approvals", "turns", ...]}],
//!  "truncated": bool}
//! ```
//!
//! - `delegates`: the access grants whose target is the user (the ones in force now; `?all=true` adds revoked and expired ones). `null`
//!   when the caller lacks `read admin:access_grants`, the grant `GET /admin/access-grants` needs: the report never shows what that
//!   route would refuse.
//! - `operators`: the ACTIVE users who see every user's data by role: bound to roles (directly or through a group) that grant `read` or
//!   `admin` on at least one of [`SEES`] (`admin:approvals`, `admin:turns`, `admin:agent_runs`, `admin:tasks`, `admin:usage`,
//!   `admin:audit`, `admin:conversations`, `admin:exports`) or on `admin:*`. `sees` names which of them the operator holds (the engine's own matching
//!   decides: `admin:*` covers all, `admin` covers `read`); `via` the role and binding each came through, sorted and without repeats.
//!   Disabled, pending and erased users are not listed. The user asked about appears in `operators` when they are one.
//! - `truncated`: more than [`MAX`] operators or delegates existed; the lists hold the first [`MAX`] (by username; newest first).
//!
//! Access: `read admin:roles` (the route's class) plus `read admin:users` and `read admin:groups`, the handler-level reads of the
//! effective-permissions report, because the answer shows which user holds which role. One query over role permissions, bindings and
//! memberships serves the operators part.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use kubeclaw_policy::{Grant, PermissionSet, ResourceRef, Verb};
use kubeclaw_store::access_grant::{self, ListFilter};
use kubeclaw_store::authz_grants::{holders_of, HolderGrant};
use serde::Deserialize;
use serde_json::{json, Value};

use super::access::{Access, AdminRoutes, Authed};
use super::access_grant_routes::{view, Qualifier};
use super::error::AdminError;
use super::permissions_routes::{holds_read, require_reads, subject};
use super::strict::{AdminPath, StrictQuery};
use super::{userref, AdminState};

/// The `admin:` resources whose `read` lets an operator see every user's data, in report order.
pub(crate) const SEES: [&str; 8] = [
    "approvals",
    "turns",
    "agent_runs",
    "tasks",
    "usage",
    "audit",
    "conversations",
    "exports",
];

/// The most operators (and delegates) the report lists.
pub(crate) const MAX: usize = 500;

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new().get(
        "/admin/users/:username/watchers",
        watchers_route,
        Access::read("admin:roles"),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WatchersQuery {
    all: Option<bool>,
}

fn internal(what: &str, e: impl std::fmt::Display) -> AdminError {
    tracing::error!(error = %format!("{e:#}"), "{what} failed");
    AdminError::internal()
}

fn verb_of(s: &str) -> Option<Verb> {
    match s {
        "read" => Some(Verb::Read),
        "admin" => Some(Verb::Admin),
        _ => None,
    }
}

/// The patterns to look for in `role_permission`: each [`SEES`] resource and the wildcard that covers them.
fn patterns() -> Vec<String> {
    SEES.iter()
        .map(|s| format!("admin:{s}"))
        .chain(["admin:*".to_string()])
        .collect()
}

/// One operator from the rows of one user (rows of a user are adjacent): what they see and how, or `None` when nothing.
fn operator(rows: &[HolderGrant]) -> Option<Value> {
    let grants: Vec<Option<Grant>> = rows
        .iter()
        .map(|r| {
            verb_of(&r.verb).map(|verb| Grant {
                verb,
                resource: ResourceRef(r.resource.clone()),
            })
        })
        .collect();
    let all = PermissionSet(grants.iter().flatten().cloned().collect());
    let sees: Vec<&str> = SEES
        .iter()
        .copied()
        .filter(|s| all.allows(Verb::Read, &format!("admin:{s}")))
        .collect();
    if sees.is_empty() {
        return None;
    }
    // A source counts when its own grant covers at least one resource the user sees.
    let mut via: Vec<(&str, &str, Option<&str>)> = rows
        .iter()
        .zip(&grants)
        .filter(|(_, g)| {
            g.as_ref().is_some_and(|g| {
                sees.iter().any(|s| {
                    PermissionSet(vec![g.clone()]).allows(Verb::Read, &format!("admin:{s}"))
                })
            })
        })
        .map(|(r, _)| (r.role.as_str(), r.subject_kind.as_str(), r.group.as_deref()))
        .collect();
    via.sort();
    via.dedup();
    let first = &rows[0];
    Some(json!({
        "user": userref::reference(first.user_id, &first.username, first.integration),
        "via": via.into_iter().map(|(role, kind, group)| json!({"role": role, "subject_kind": kind, "group": group})).collect::<Vec<_>>(),
        "sees": sees,
    }))
}

/// The operators of `rows` (ordered by user), at most [`MAX`]; the flag is true when there were more.
fn operators(rows: &[HolderGrant]) -> (Vec<Value>, bool) {
    let mut out = Vec::new();
    for group in rows.chunk_by(|a, b| a.user_id == b.user_id) {
        if let Some(op) = operator(group) {
            if out.len() == MAX {
                return (out, true);
            }
            out.push(op);
        }
    }
    (out, false)
}

/// The access grants onto the user as the operator view, and whether more than [`MAX`] matched.
async fn delegates(
    state: &AdminState,
    user: uuid::Uuid,
    all: bool,
) -> Result<(Vec<Value>, bool), AdminError> {
    let filter = ListFilter {
        delegate: None,
        target: Some(user),
        active: if all { None } else { Some(true) },
    };
    let mut rows = access_grant::list_page(&state.pool, filter, None, MAX as i64 + 1)
        .await
        .map_err(|e| internal("delegate lookup", e))?;
    let truncated = rows.len() > MAX;
    rows.truncate(MAX);
    let flags = Qualifier::default().flags(state, &rows).await?;
    let items = rows.iter().zip(flags).map(|(g, q)| view(g, q)).collect();
    Ok((items, truncated))
}

/// `GET /admin/users/:username/watchers[?all=true]` (see the module header). `404` for an unknown user.
async fn watchers_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(username): AdminPath<String>,
    StrictQuery(q): StrictQuery<WatchersQuery>,
) -> Result<Json<Value>, AdminError> {
    require_reads(&state, principal, false).await?;
    let user = subject(&state, &username, "username").await?;
    let (delegates, delegates_truncated) =
        if holds_read(&state, principal, "admin:access_grants").await? {
            let (items, truncated) = delegates(&state, user.id, q.all.unwrap_or(false)).await?;
            (Value::from(items), truncated)
        } else {
            (Value::Null, false)
        };
    let rows = holders_of(&state.pool, &patterns())
        .await
        .map_err(|e| internal("operator lookup", e))?;
    let (operators, operators_truncated) = operators(&rows);
    Ok(Json(json!({
        "user": user.reference(),
        "delegates": delegates,
        "operators": operators,
        "truncated": delegates_truncated || operators_truncated,
    })))
}

/// The declarations of this route.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![doc(
        "GET",
        "/admin/users/:username/watchers",
        "Who can see this user: delegates by access grant and operators by role (a report).",
        "users",
    )
    .query(
        "all",
        boolean(),
        "Include revoked, expired and inactive grants in `delegates`.",
    )
    .ok(200, r("Watchers"))]
}
