//! `GET` / `PUT /admin/registration` (spec R18, R19).
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use kubeclaw_store::registration_policy::{self, RegistrationPolicyRecord};
use serde::{Deserialize, Serialize};

use super::error::AdminError;
use super::strict::{NoParams, StrictJson, StrictQuery};
use super::access::Authed;
use super::userref::UserRefs;
use super::{AdminState};


#[derive(Serialize)]
pub struct RegistrationView {
    mode: &'static str,
    allowed_groups: Vec<String>,
    allowed_email_domains: Vec<String>,
    pending_max: i32,
    #[serde(serialize_with = "super::timefmt::ser::dt")]
    updated_at: chrono::DateTime<chrono::Utc>,
    /// A user reference (`null` when no user set the policy yet).
    updated_by: serde_json::Value,
}

impl RegistrationView {
    async fn load(state: &AdminState, r: RegistrationPolicyRecord) -> Result<Self, AdminError> {
        let users = UserRefs::load(&state.pool, r.updated_by.into_iter().collect()).await?;
        Ok(Self {
            mode: r.policy.mode.as_str(),
            allowed_groups: r.policy.allowed_groups,
            allowed_email_domains: r.policy.allowed_email_domains,
            pending_max: r.policy.pending_max,
            updated_at: r.updated_at,
            updated_by: users.opt(r.updated_by),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutBody {
    mode: String,
    #[serde(default)]
    allowed_groups: Vec<String>,
    #[serde(default)]
    allowed_email_domains: Vec<String>,
    /// A `Number`, not `i64`: an out-of-range integer is a 422 on `pending_max`, not a generic body rejection.
    pending_max: serde_json::Number,
}

pub async fn get_registration_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<RegistrationView>, AdminError> {
    let rec = registration_policy::get(&state.pool).await.map_err(|e| {
        tracing::error!(error = %e, "reading the registration policy failed");
        AdminError::internal()
    })?;
    Ok(Json(RegistrationView::load(&state, rec).await?))
}

pub async fn put_registration_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<PutBody>,
) -> Result<Json<RegistrationView>, AdminError> {
    let policy = registration_policy::normalize(
        &body.mode,
        body.allowed_groups,
        body.allowed_email_domains,
        // Anything that is not an in-range integer maps to a value `normalize` refuses.
        body.pending_max.as_i64().unwrap_or(i64::MAX),
    )
    .map_err(|e| {
        AdminError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_registration_policy",
            format!("{}: {}", e.field, e.message),
        )
        .with_field(e.field)
    })?;
    let rec = registration_policy::put(&state.pool, &policy, principal.0).await.map_err(|e| {
        tracing::error!(error = %e, "writing the registration policy failed");
        AdminError::internal()
    })?;
    tracing::info!(admin = %principal.0, kind = "registration", action = "put", summary = %registration_policy::summary(&policy), "admin registration policy set");
    Ok(Json(RegistrationView::load(&state, rec).await?))
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let policy = obj_opt(
        vec![("mode", enum_of(&super::openapi::enums::registration_modes())), ("pending_max", integer())],
        vec![("allowed_groups", array(string())), ("allowed_email_domains", array(string()))],
    );
    vec![
        doc("GET", "/admin/registration", "The install-wide registration policy.", "registration").ok(200, r("Registration")),
        doc("PUT", "/admin/registration", "Replace the registration policy.", "registration")
            .body(policy)
            .ok(200, r("Registration"))
            .errors(&["invalid_registration_policy"]),
    ]
}
