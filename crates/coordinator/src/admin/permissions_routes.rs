//! Operator answers about authorization (API programme cycle F, finding F-06; docs/specs/2026-12-06-v2-api-consistency.md O9):
//!
//! - `GET /admin/users/:username/effective-permissions[?channel_instance=]`: what a user can do, with where each grant comes from.
//! - `POST /admin/authz/check`: the decision the policy engine WOULD take for a request, with the grant that matched.
//!
//! Both are READ-ONLY and operator routes (`/admin`, grant-gated by the access table plus the handler's extra reads below).
//!
//! Equivalence rule (what keeps these from revealing more than the caller could already compute): an operator who can read roles
//! (`read admin:roles`: role permissions and bindings), users (`read admin:users`) and groups (`read admin:groups`: memberships) can
//! derive the effective grants and their sources by hand; that is exactly the access class here (the middleware checks the first, the
//! handler the other two). With `channel_instance` the ceiling is also derivable from `read admin:channel_instances` (the instance and
//! its `ceiling_role`) and `read admin:channels` (the type's verification, which decides the trust cap), so those two are required too.
//! An operator holding only `admin:users` therefore learns no role contents. The `delegated` section is a different source: access
//! grants (counterpart usernames, scopes, expiry), which `GET /admin/access-grants` serves under `read admin:access_grants`. It is
//! included only for a caller who holds that read (checked like the other handler-level reads); for any other caller the key is
//! present and `null`, so the report never shows what the grants route would refuse.
//!
//! The decision itself is the policy engine's own (`PolicyEngine::evaluate`, the code `authorize` records), so the answer can never
//! disagree with the real check; the dry run writes no `authz_audit` row for the subject (the operator's own gate checks are audited like
//! every admin call) and spends no quota. An engine that cannot answer a dry run is `501 not_supported`.
//!
//! What a dry run does NOT say: both routes answer the POLICY question only. `allowed: true` does not mean the call will run; the real
//! call can still be refused by tool availability (only foreground registry tools are offered through the API), approval gating,
//! argument guards, quotas and caps, the API-enabled switch, and the agent-profile mode and model rules. The schedule self-resource
//! exemption (a `schedule:<uuid>` the channel's raw ceiling names exactly is exempt from the trust cap) is modelled by
//! `POST /admin/authz/check` (it decides the one request) but NOT by the effective-permissions report's `ceiling` and
//! `effective_on_channel`, which list permissions and decide no request: such a grant is missing from that list although the real check
//! allows it.

#![allow(clippy::result_large_err)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use kubeclaw_policy::{AuthzRequest, Evaluation, PermissionSet, ResourceRef, Verb};
use kubeclaw_store::authz_grants::GrantSource;
use kubeclaw_store::{rbac, ChannelInstanceId, PrincipalId};
use serde::Deserialize;
use serde_json::{json, Value};

use super::access::{Access, AdminRoutes, Authed};
use super::error::AdminError;
use super::escalation::verb_str;
use super::session_routes::{effective_permissions, is_operator, permission_views, PermissionView};
use super::strict::{AdminPath, NoParams, StrictJson, StrictQuery};
use super::{require_admin_grant, timefmt, userref, AdminState};

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .get(
            "/admin/users/:username/effective-permissions",
            effective_route,
            Access::read("admin:roles"),
        )
        .post(
            "/admin/authz/check",
            check_route,
            Access::read("admin:roles"),
        )
}

fn internal(what: &str, e: impl std::fmt::Display) -> AdminError {
    tracing::error!(error = %format!("{e:#}"), "{what} failed");
    AdminError::internal()
}

/// The error of a policy dry run: `501 not_supported` for an engine that has none, otherwise a logged `500`.
fn dry_run_error(what: &str, e: anyhow::Error) -> AdminError {
    if kubeclaw_policy::is_unsupported(&e) {
        return AdminError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_supported",
            "the policy engine of this installation cannot answer a dry run",
        );
    }
    internal(what, e)
}

/// Whether `principal` holds `read <resource>`, by the same audited grant check as [`require_reads`] (a denial is `false`, not an error).
pub(crate) async fn holds_read(
    state: &AdminState,
    principal: PrincipalId,
    resource: &str,
) -> Result<bool, AdminError> {
    match require_admin_grant(state.policy.as_ref(), principal, resource, Verb::Read).await {
        Ok(()) => Ok(true),
        Err(e) if e.status == StatusCode::FORBIDDEN => Ok(false),
        Err(e) => Err(e),
    }
}

/// The reads beyond the middleware's `read admin:roles`: users and groups always, the channel's two when a channel is named.
pub(crate) async fn require_reads(
    state: &AdminState,
    principal: PrincipalId,
    channel: bool,
) -> Result<(), AdminError> {
    let mut resources = vec!["admin:users", "admin:groups"];
    if channel {
        resources.extend(["admin:channel_instances", "admin:channels"]);
    }
    for resource in resources {
        require_admin_grant(state.policy.as_ref(), principal, resource, Verb::Read).await?;
    }
    Ok(())
}

pub(crate) struct Subject {
    pub(crate) id: uuid::Uuid,
    pub(crate) username: String,
    pub(crate) status: String,
    pub(crate) integration: bool,
}

impl Subject {
    pub(crate) fn reference(&self) -> Value {
        userref::reference(self.id, &self.username, self.integration)
    }
    fn active(&self) -> bool {
        self.status == "active"
    }
}

pub(crate) async fn subject(
    state: &AdminState,
    username: &str,
    field: &'static str,
) -> Result<Subject, AdminError> {
    match rbac::user_row_by_username(&state.pool, username)
        .await
        .map_err(|e| internal("user lookup", e))?
    {
        Some((id, username, status, _, _, integration)) => Ok(Subject {
            id,
            username,
            status,
            integration,
        }),
        None => Err(AdminError::not_found("no such user").with_field(field)),
    }
}

async fn channel_id(state: &AdminState, id: &str) -> Result<ChannelInstanceId, AdminError> {
    match kubeclaw_store::registry::get_channel_instance(&state.pool, id)
        .await
        .map_err(|e| internal("channel instance lookup", e))?
    {
        Some(_) => Ok(ChannelInstanceId(id.to_string())),
        None => {
            Err(AdminError::not_found("no such channel instance").with_field("channel_instance"))
        }
    }
}

/// `{role, subject_kind, group}` of each source of one grant; `group` is `null` for a binding to the user itself.
fn via(sources: &[&GrantSource]) -> Vec<Value> {
    // Sorted first: `dedup` removes only ADJACENT duplicates, and the sources of one grant arrive ordered by (resource, verb, role, ...),
    // so the same role reached through two groups would otherwise repeat.
    let mut v: Vec<(&str, &str, Option<&str>)> = sources
        .iter()
        .map(|s| (s.role.as_str(), s.subject_kind.as_str(), s.group.as_deref()))
        .collect();
    v.sort();
    v.dedup();
    v.into_iter()
        .map(|(role, kind, group)| json!({"role": role, "subject_kind": kind, "group": group}))
        .collect()
}

/// The sources of each `(verb, resource)` in `sources`.
fn by_grant(sources: &[GrantSource]) -> BTreeMap<(&str, &str), Vec<&GrantSource>> {
    let mut m: BTreeMap<(&str, &str), Vec<&GrantSource>> = BTreeMap::new();
    for s in sources {
        m.entry((s.verb.as_str(), s.resource.as_str()))
            .or_default()
            .push(s);
    }
    m
}

fn plain(views: &[PermissionView]) -> Vec<Value> {
    views
        .iter()
        .map(|p| json!({"verb": p.verb, "resource": p.resource}))
        .collect()
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /admin/users/:username/effective-permissions

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EffectiveQuery {
    channel_instance: Option<String>,
}

/// The `permissions` of the report: each effective grant of the ENGINE's set, annotated with its sources. A grant the provenance query
/// does not find (a race with a role edit) keeps an empty `via` rather than vanishing.
fn permission_entries(views: &[PermissionView], sources: &[GrantSource]) -> Vec<Value> {
    let by = by_grant(sources);
    views
        .iter()
        .map(|p| {
            let v = by
                .get(&(p.verb, p.resource.as_str()))
                .map(|s| via(s))
                .unwrap_or_default();
            json!({"verb": p.verb, "resource": p.resource, "via": v})
        })
        .collect()
}

fn delegated_view(d: &crate::delegation::OfUser) -> Value {
    let grant = |g: &kubeclaw_store::access_grant::GrantRow, role: &str, other: Value| json!({"id": g.id, role: other, "scopes": g.scopes, "expires_at": timefmt::value(g.expires_at), "active": g.active});
    json!({
        "as_delegate": d.as_delegate.iter().map(|g| grant(g, "target", crate::delegation::user_label(g.target_id, &g.target_username, g.target_integration))).collect::<Vec<_>>(),
        "as_target": d.as_target.iter().map(|g| grant(g, "delegate", crate::delegation::user_label(g.delegate_id, &g.delegate_username, g.delegate_integration))).collect::<Vec<_>>(),
        "truncated": d.truncated,
    })
}

/// `ceiling` and `effective_on_channel` of the report: both `null` without a channel. The ceiling is what the ENGINE intersects with
/// (`PolicyEngine::channel_ceiling`: bound roles' permissions, narrowed by the trust cap); the effective set is `PermissionSet::effective`,
/// the engine's own intersection of the user's grants with it.
async fn channel_part(
    state: &AdminState,
    grants: &PermissionSet,
    channel: Option<ChannelInstanceId>,
) -> Result<(Value, Value), AdminError> {
    let Some(channel) = channel else {
        return Ok((Value::Null, Value::Null));
    };
    let report = state
        .policy
        .channel_ceiling(&channel)
        .await
        .map_err(|e| dry_run_error("channel ceiling", e))?;
    let roles = kubeclaw_store::authz_grants::channel_ceiling_roles(&state.pool, &channel.0)
        .await
        .map_err(|e| internal("ceiling roles", e))?;
    let effective = PermissionSet::effective(grants, Some(&report.capped));
    let ceiling = json!({
        "channel_instance": channel.0,
        "roles": roles,
        "cap_role": report.cap_role,
        "permissions": plain(&permission_views(&report.capped)),
    });
    Ok((ceiling, json!(plain(&permission_views(&effective)))))
}

/// `GET /admin/users/:username/effective-permissions[?channel_instance=<id>]`: a report, not a collection. `permissions` are the grants the
/// engine computes for the admin listener (the user's own and their groups', no ceiling), each with its sources; empty (and
/// `is_operator` false) for a user who is not active, because `authorize` denies everything for such a user. An erased user keeps its
/// row and shows as `disabled` with no grants (erasure deleted its bindings). 404 for an unknown user or channel instance.
pub(crate) async fn effective_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(username): AdminPath<String>,
    StrictQuery(q): StrictQuery<EffectiveQuery>,
) -> Result<Json<Value>, AdminError> {
    require_reads(&state, principal, q.channel_instance.is_some()).await?;
    let user = subject(&state, &username, "username").await?;
    let channel = match &q.channel_instance {
        Some(id) => Some(channel_id(&state, id).await?),
        None => None,
    };
    let target = PrincipalId(user.id);
    let (views, grants, sources) = if user.active() {
        let views = effective_permissions(state.policy.as_ref(), target).await?;
        let grants = state
            .policy
            .effective_grants(target)
            .await
            .map_err(|e| internal("effective grants", e))?;
        let sources = kubeclaw_store::authz_grants::user_and_group_grant_sources(
            &state.pool,
            &user.id.to_string(),
        )
        .await
        .map_err(|e| internal("grant sources", e))?;
        (views, grants, sources)
    } else {
        (Vec::new(), PermissionSet::default(), Vec::new())
    };
    let (ceiling, on_channel) = channel_part(&state, &grants, channel).await?;
    // Access grants are served to `read admin:access_grants` only (`GET /admin/access-grants`): without it the key is `null`.
    let delegated = if holds_read(&state, principal, "admin:access_grants").await? {
        let of_user = crate::delegation::of_user(&state.pool, user.id)
            .await
            .map_err(|e| internal("delegated grants", e))?;
        delegated_view(&of_user)
    } else {
        Value::Null
    };
    let (count, approvals_count, tool_scoped_count) =
        kubeclaw_store::api_key::usable_counts(&state.pool, user.id)
            .await
            .map_err(|e| internal("key counts", e))?;
    Ok(Json(json!({
        "user": user.reference(),
        "status": user.status,
        "permissions": permission_entries(&views, &sources),
        "is_operator": is_operator(&views),
        "delegated": delegated,
        "api_keys": {"count": count, "approvals_count": approvals_count, "tool_scoped_count": tool_scoped_count},
        "ceiling": ceiling,
        "effective_on_channel": on_channel,
    })))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// POST /admin/authz/check

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckRequest {
    user: String,
    verb: String,
    resource: String,
    channel_instance: Option<String>,
}

fn parse_verb(verb: &str) -> Result<Verb, AdminError> {
    match verb {
        "invoke" => Ok(Verb::Invoke),
        "read" => Ok(Verb::Read),
        "admin" => Ok(Verb::Admin),
        _ => Err(AdminError::bad_request(
            "invalid_verb",
            "the verb is not valid (expected invoke, read or admin)",
        )
        .with_field("verb")),
    }
}

fn check_view(
    user: &Subject,
    e: &Evaluation,
    sources: &[GrantSource],
    ceiling_roles: Vec<String>,
) -> Value {
    let matched = e.matched.as_ref().map(|g| {
        let (verb, resource) = (verb_str(g.verb), g.resource.0.as_str());
        let from: Vec<&GrantSource> = sources
            .iter()
            .filter(|s| s.verb == verb && s.resource == resource)
            .collect();
        json!({"verb": verb, "resource": resource, "via": via(&from)})
    });
    let ceiling = e
        .ceiling
        .as_ref()
        .map(|c| json!({"roles": ceiling_roles, "cap_role": c.cap_role, "allowed": c.allowed}));
    json!({
        "user": user.reference(),
        "allowed": matches!(e.decision, kubeclaw_policy::Decision::Allow),
        "reason": e.outcome.as_code(),
        "matched": matched,
        "ceiling": ceiling,
        "user_status": user.status,
    })
}

/// `POST /admin/authz/check` `{user, verb, resource, channel_instance?}`: a dry run. `200` with the engine's own decision for that request
/// (`PolicyEngine::evaluate`, the computation `authorize` records): `allowed`, `reason` (`allowed`, `user_inactive`, `no_grant`,
/// `ceiling_denied`, `cap_denied`), `matched` (the user's own or group grant that covers the request, with its sources; `null` when none),
/// `ceiling` (`null` without a channel) and `user_status`. Writes no `authz_audit` row and spends no quota. It answers the POLICY
/// question only: `allowed: true` does not mean the call will run (see the module header).
pub(crate) async fn check_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<CheckRequest>,
) -> Result<Json<Value>, AdminError> {
    require_reads(&state, principal, body.channel_instance.is_some()).await?;
    let verb = parse_verb(&body.verb)?;
    if !rbac::valid_resource_string(&body.resource) {
        return Err(AdminError::bad_request(
            "invalid_resource",
            "the resource is not a valid resource string",
        )
        .with_field("resource"));
    }
    let user = subject(&state, &body.user, "user").await?;
    let channel = match &body.channel_instance {
        Some(id) => Some(channel_id(&state, id).await?),
        None => None,
    };
    let evaluation = state
        .policy
        .evaluate(&AuthzRequest {
            principal: PrincipalId(user.id),
            verb,
            resource: ResourceRef(body.resource.clone()),
            channel: channel.clone(),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .map_err(|e| dry_run_error("authorization dry run", e))?;
    let sources = kubeclaw_store::authz_grants::user_and_group_grant_sources(
        &state.pool,
        &user.id.to_string(),
    )
    .await
    .map_err(|e| internal("grant sources", e))?;
    let roles = match &channel {
        Some(c) => kubeclaw_store::authz_grants::channel_ceiling_roles(&state.pool, &c.0)
            .await
            .map_err(|e| internal("ceiling roles", e))?,
        None => Vec::new(),
    };
    Ok(Json(check_view(&user, &evaluation, &sources, roles)))
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let check = obj_opt(
        vec![
            ("user", string()),
            ("verb", enum_of(&super::openapi::enums::verbs())),
            ("resource", string()),
        ],
        vec![("channel_instance", nullable(string()))],
    );
    vec![
        doc("GET", "/admin/users/:username/effective-permissions", "What a user may do, with the role and binding behind each grant (a report).", "users")
            .query("channel_instance", string(), "Also the ceiling of this channel instance and what the user may do through it.")
            .ok(200, r("EffectivePermissions"))
            .errors(&["not_supported"]),
        doc("POST", "/admin/authz/check", "A dry run of the policy engine: would this request be allowed, and why. Writes nothing.", "authz")
            .body(check)
            .ok(200, r("AuthzCheck"))
            .errors(&["invalid_verb", "invalid_resource", "not_supported"]),
    ]
}
