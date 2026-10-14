//! `PUT|GET|DELETE /admin/quota` (S3-T1, PROJECT-STATE risk 50 "Anonymous
//! quota administration gap" / docs/specs/2026-09-25-v2-registry-authz.md
//! A22). Same shape as `channel_instance_routes.rs`: per-kind grant check
//! before any validation or DB access, fail-closed, a structured log line
//! for every write.
//!
//! No escalation guard here (unlike `role_routes.rs`/`binding_routes.rs`):
//! a quota bucket bounds resource consumption, it grants no permission, so
//! there is nothing for `admin:quota` to dominate or be dominated by --
//! `require_admin_grant` is the whole authorization story for this route.
//!
//! `subject.user = "anonymous"` is not special-cased: it resolves through
//! the exact same `"user"` table lookup as any other username (the
//! anonymous principal is a real row, `0010_anonymous_principal.sql`), and
//! that is deliberate -- provisioning it a bucket here is the ONLY way
//! `crate::quota::check_and_consume`'s `AnonymousDenied` fail-closed
//! carve-out ever turns into `Allow` for a fresh install (its own doc
//! comment explains why anonymous access can never fall back to
//! "unrestricted" the way a named principal's missing bucket does).
//! Deleting that bucket again puts anonymous access back to denied, not
//! back to unrestricted -- the asymmetry with a named user's delete is
//! real and is called out on `delete_quota_route` below and in the CLI's
//! own help text.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_store::registry;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::quota::{self, BucketSubject, PutBucketOutcome, QuotaKind};

use super::error::AdminError;
use super::pagination::{AdminQuery, Page, PageQuery};
use super::validation;
use super::{authenticated_principal, require_admin_grant, AdminJson, AdminState};
use kubeclaw_policy::Verb;

const GRANT: &str = "admin:quota";

fn no_body(status: StatusCode) -> AdminError {
    AdminError::from(status)
}

/// The wire shape of a quota bucket's subject: exactly one of `user`
/// (a username, including `"anonymous"`) or `channel_instance` (an id).
/// Both directions (request and response) use the same shape, so it derives
/// both `Deserialize` and `Serialize`; `skip_serializing_if` keeps a
/// response from ever emitting the unused half as an explicit `null`.
#[derive(Debug, Deserialize, Serialize, Default)]
pub(crate) struct QuotaSubjectWire {
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel_instance: Option<String>,
}

/// Resolves a wire subject to a `quota::BucketSubject`, 404 if the named
/// user or channel instance does not exist. Callers must run
/// `validation::quota_subject_error` first -- this assumes exactly one
/// field is `Some` (the `expect` below documents that assumption, it does
/// not itself enforce it).
async fn resolve_subject(
    pool: &PgPool,
    wire: &QuotaSubjectWire,
) -> Result<BucketSubject, AdminError> {
    if let Some(username) = &wire.user {
        let id: Option<uuid::Uuid> =
            sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
                .bind(username)
                .fetch_optional(pool)
                .await
                .map_err(|_| AdminError::internal())?;
        let id = id.ok_or_else(|| {
            AdminError::not_found(format!("no user named `{username}`")).with_field("user")
        })?;
        Ok(BucketSubject::Principal(id))
    } else {
        let channel_instance = wire
            .channel_instance
            .as_ref()
            .expect("quota_subject_error already proved exactly one field is Some");
        registry::get_channel_instance(pool, channel_instance)
            .await
            .map_err(|_| AdminError::internal())?
            .ok_or_else(|| {
                AdminError::not_found(format!("no channel instance `{channel_instance}`"))
                    .with_field("channel_instance")
            })?;
        Ok(BucketSubject::Channel(channel_instance.clone()))
    }
}

#[derive(Deserialize)]
pub(crate) struct PutQuotaRequest {
    subject: QuotaSubjectWire,
    kind: String,
    capacity: f64,
    refill_per_second: f64,
}

/// `PUT /admin/quota`: upsert a bucket (S3-T1). Order: auth, grant, request
/// shape (subject exclusivity, known kind, capacity > 0, refill >= 0 --
/// all 400 on failure, before any DB round trip), subject resolution (404
/// if the named user/channel_instance does not exist), then the upsert
/// itself (`crate::quota::put_bucket`'s own doc comment covers the
/// create-fills-to-capacity / update-clamps-to-capacity behaviour).
pub async fn put_quota_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminJson(body): AdminJson<PutQuotaRequest>,
) -> Result<StatusCode, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;

    if let Some(msg) = validation::quota_subject_error(
        body.subject.user.as_deref(),
        body.subject.channel_instance.as_deref(),
    ) {
        return Err((StatusCode::BAD_REQUEST, msg.to_string()).into());
    }
    let kind = QuotaKind::parse(&body.kind).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            format!("{:?} is not a valid quota kind", body.kind),
        )
    })?;
    if let Some(msg) = validation::quota_capacity_error(body.capacity) {
        return Err((StatusCode::BAD_REQUEST, msg.to_string()).into());
    }
    if let Some(msg) = validation::quota_refill_error(body.refill_per_second) {
        return Err((StatusCode::BAD_REQUEST, msg.to_string()).into());
    }

    let subject = resolve_subject(&state.pool, &body.subject).await?;

    match quota::put_bucket(
        &state.pool,
        &subject,
        kind,
        body.capacity,
        body.refill_per_second,
    )
    .await
    {
        Ok(outcome) => {
            let (status, outcome_str) = match outcome {
                PutBucketOutcome::Created => (StatusCode::CREATED, "created"),
                PutBucketOutcome::Updated => (StatusCode::OK, "updated"),
            };
            tracing::info!(
                admin = %principal.0, kind = "quota", subject = ?body.subject, quota_kind = %body.kind,
                capacity = body.capacity, refill_per_second = body.refill_per_second,
                action = "put", outcome = outcome_str, "admin quota put"
            );
            Ok(status)
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}

#[derive(Serialize)]
pub(crate) struct QuotaBucketResponse {
    subject: QuotaSubjectWire,
    kind: String,
    capacity: f64,
    refill_per_second: f64,
    tokens: f64,
}

impl From<quota::QuotaBucketRow> for QuotaBucketResponse {
    fn from(row: quota::QuotaBucketRow) -> Self {
        QuotaBucketResponse {
            subject: QuotaSubjectWire {
                user: row.principal_username,
                channel_instance: row.channel_instance_id,
            },
            kind: row.kind,
            capacity: row.capacity,
            refill_per_second: row.refill_per_second,
            tokens: row.tokens,
        }
    }
}

/// `GET /admin/quota`: list every bucket. No escalation guard, same
/// reasoning as `list_roles_route` -- a read carries no escalation risk.
pub async fn list_quota_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<QuotaBucketResponse>>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Read).await?;
    let page = page.resolve()?;
    let buckets = quota::list_buckets(&state.pool)
        .await
        .map_err(|_| AdminError::internal())?
        .into_iter()
        .map(QuotaBucketResponse::from)
        .collect();
    Ok(Json(Page::from_all(buckets, &page, |b| {
        vec![
            b.subject.user.clone().unwrap_or_default(),
            b.subject.channel_instance.clone().unwrap_or_default(),
            b.kind.clone(),
        ]
    })))
}

#[derive(Deserialize)]
pub(crate) struct DeleteQuotaRequest {
    subject: QuotaSubjectWire,
    kind: String,
}

/// `DELETE /admin/quota` (same subject+kind shape as `PUT`). Removing a
/// bucket is NOT symmetric across subjects: for a named user/channel
/// instance it makes that kind UNRESTRICTED again (`check_and_consume`'s own
/// doc comment: a missing bucket is opt-in, not deny, for anyone but the
/// anonymous principal); for the anonymous principal specifically it makes
/// that kind DENIED (the fail-closed carve-out `check_and_consume` applies
/// to it). This route performs the delete uniformly either way -- the
/// asymmetry is in what happens next inside `check_and_consume`, not in
/// this route's own behaviour.
pub async fn delete_quota_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminJson(body): AdminJson<DeleteQuotaRequest>,
) -> Result<StatusCode, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;

    if let Some(msg) = validation::quota_subject_error(
        body.subject.user.as_deref(),
        body.subject.channel_instance.as_deref(),
    ) {
        return Err((StatusCode::BAD_REQUEST, msg.to_string()).into());
    }
    let kind = QuotaKind::parse(&body.kind).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            format!("{:?} is not a valid quota kind", body.kind),
        )
    })?;

    let subject = resolve_subject(&state.pool, &body.subject).await?;

    match quota::delete_bucket(&state.pool, &subject, kind).await {
        Ok(true) => {
            tracing::info!(
                admin = %principal.0, kind = "quota", subject = ?body.subject, quota_kind = %body.kind,
                action = "delete", "admin quota delete"
            );
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(AdminError::not_found("no such quota bucket")),
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}
