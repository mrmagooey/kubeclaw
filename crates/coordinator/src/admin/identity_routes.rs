//! Identity operator tools: `GET /admin/identities[?needs_relink=true|false][&channel_instance=<id>]` and
//! `POST /admin/identities/clear-relink`. Both need `admin:users`, exactly like linking and unlinking.

use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use kubeclaw_store::audit::insert_identity_audit;
use kubeclaw_store::identity::{self, RelinkEntry};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::{json, Value};

use super::error::AdminError;
use super::strict::{strict_page, AdminPath, NoParams, StrictJson, StrictPage, StrictQuery};
use super::escalation;
use super::pagination::{exactly, Page};
use super::access::Authed;
use super::{AdminState};


#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListIdentitiesQuery {
    needs_relink: Option<bool>,
    channel_instance: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListIdentitiesQuery);

/// One identity link as the admin API shows it: the store entry with its user as a reference (`user`), not `user_id` + `username`.
pub(crate) fn identity_json(e: &RelinkEntry, users: &super::userref::UserRefs) -> serde_json::Value {
    json!({
        "user": users.get(e.user_id),
        "provider": e.provider,
        "subject": e.subject,
        "fingerprint_pinned": e.fingerprint_pinned,
        "needs_relink": e.needs_relink,
    })
}

/// The identity of one entry, as [`identity_json`] renders it (one user lookup).
pub(crate) async fn identity_view(state: &AdminState, e: &RelinkEntry) -> Result<serde_json::Value, AdminError> {
    let users = super::userref::UserRefs::load(&state.pool, vec![e.user_id]).await?;
    Ok(identity_json(e, &users))
}

/// Every identity link, ordered by `(provider, subject)`. `needs_relink=true|false` and `channel_instance=<id>` are optional
/// filters; bad input is a JSON 400.
pub async fn list_identities_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ListIdentitiesQuery>,
) -> Result<Json<Page<serde_json::Value>>, AdminError> {
    let page = q.page().resolve()?;
    let after = exactly::<2>(&page.after)?.map(|[p, s]| (p.clone(), s.clone()));
    let provider = q.channel_instance.map(|i| format!("channel:{i}"));
    let rows = identity::list_identities(
        &state.pool,
        provider.as_deref(),
        q.needs_relink,
        page.limit + 1,
        after,
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "listing identities failed");
        AdminError::internal()
    })?;
    let page = Page::from_probe(rows, page.limit, |r| vec![r.provider.clone(), r.subject.clone()]);
    let users = super::userref::UserRefs::load(&state.pool, page.items.iter().map(|e| e.user_id).collect()).await?;
    Ok(Json(page.map(|e| identity_json(&e, &users))))
}

/// `GET /admin/identities/:provider/:subject`: one identity link (both segments percent-encoded). 404 when unlinked.
pub async fn get_identity_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath((provider, subject)): AdminPath<(String, String)>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let entry = identity::get_identity(&state.pool, &provider, &subject)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(|| AdminError::not_found("no such identity link"))?;
    Ok(Json(identity_view(&state, &entry).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClearRelinkRequest {
    channel_instance: String,
    native_identity: Option<String>,
}

/// Clears `needs_relink` for one identity or a whole instance (fingerprints are kept) and writes ONE audit row.
pub async fn clear_relink_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(req): StrictJson<ClearRelinkRequest>,
) -> Result<Json<Value>, AdminError> {
    let provider = format!("channel:{}", req.channel_instance);
    // A10: re-trusting a device identity is at least as sensitive as unlinking it. The actor must dominate every
    // affected owner (unfiltered lookup: the rows are flagged). Bulk: one non-dominated owner refuses the whole call.
    let owners: Vec<uuid::Uuid> = match req.native_identity.as_deref() {
        Some(subject) => identity::get_row(&state.pool, &provider, subject)
            .await
            .map_err(|_| AdminError::internal())?
            .map(|r| r.user_id)
            .into_iter()
            .collect(),
        None => identity::needs_relink_owners(&state.pool, &provider)
            .await
            .map_err(|_| AdminError::internal())?,
    };
    if !owners.is_empty() {
        let actor_grants = state
            .policy
            .effective_grants(principal)
            .await
            .map_err(|_| AdminError::internal())?;
        for &owner in &owners {
            let target_grants = escalation::user_reach(&state, PrincipalId(owner))
                .await
                .map_err(|_| AdminError::internal())?;
            if let Some(err) = escalation::not_dominated(&actor_grants, &target_grants) {
                escalation::log_refusal(
                    &state.pool,
                    principal,
                    "user",
                    &owner.to_string(),
                    "clear_relink",
                    &err,
                ).await;
                return Err(AdminError::forbidden_because(
                    "escalation_refused",
                    err.to_string(),
                ));
            }
        }
    }
    let cleared = identity::clear_relink(
        &state.pool,
        &provider,
        req.native_identity.as_deref(),
        &owners,
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "clearing needs_relink failed");
        AdminError::internal()
    })?;
    let via = if req.native_identity.is_some() {
        "admin_one"
    } else {
        "admin_bulk"
    };
    let reason = format!(
        "needs_relink_cleared;via={via};instance={};count={cleared}",
        req.channel_instance
    );
    insert_identity_audit(
        &state.pool,
        Some(principal.0),
        "identity:key",
        "allow",
        &reason,
        None,
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "auditing a needs_relink clear failed");
        AdminError::internal()
    })?;
    tracing::info!(admin = %principal.0, action = "clear_relink", instance = ?req.channel_instance, count = cleared, "admin cleared needs_relink");
    Ok(Json(json!({ "cleared": cleared })))
}

/// The declarations of the identity routes (two handlers are registered from `mod.rs`).
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let link = obj_opt(
        vec![("provider", string()), ("subject", string()), ("username", string())],
        vec![("fingerprint", nullable(string()))],
    );
    let clear = obj_opt(
        vec![("channel_instance", string())],
        vec![("native_identity", nullable(string()))],
    );
    vec![
        doc("GET", "/admin/identities", "List identity links, ordered by (provider, subject).", "identities")
            .paged()
            .query("needs_relink", boolean(), "Only links that do (true) or do not (false) need a relink.")
            .query("channel_instance", string(), "Only links of this channel instance.")
            .ok(200, page(r("Identity"))),
        doc("POST", "/admin/identities", "Link an identity to a user.", "identities")
            .body(link)
            .ok(201, r("Identity"))
            .errors(&["already_linked", "invalid_identity", "escalation_refused", "service_principal_refused"]),
        doc("GET", "/admin/identities/:provider/:subject", "One identity link.", "identities").ok(200, r("Identity")),
        doc("DELETE", "/admin/identities/:provider/:subject", "Unlink an identity (also when it is not linked).", "identities")
            .no_content(204)
            .errors(&["invalid_identity", "escalation_refused"]),
        doc("POST", "/admin/identities/clear-relink", "Clear `needs_relink` of one identity or a whole channel instance.", "identities")
            .body(clear)
            .ok(200, obj(vec![("cleared", integer())]))
            .errors(&["escalation_refused"]),
    ]
}
