//! `PUT|GET /admin/quota`, `GET|DELETE /admin/quota/:subject_kind/:subject/:kind` (S3-T1, PROJECT-STATE risk 50 "Anonymous
//! quota administration gap" / docs/specs/2026-09-25-v2-registry-authz.md
//! A22). Same shape as `channel_instance_routes.rs`: per-kind grant check
//! before any validation or DB access, fail-closed, a structured log line
//! for every write.
//!
//! No escalation guard here (unlike `role_routes.rs`/`binding_routes.rs`):
//! a quota bucket bounds resource consumption, it grants no permission, so
//! there is nothing for `admin:quota` to dominate or be dominated by --
//! the route's `admin:quota` grant (its access-table entry) is the whole authorization story.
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
use axum::http::StatusCode;
use axum::Json;
use kubeclaw_store::registry;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::quota::{self, BucketSubject, PutBucketOutcome, QuotaKind};

use super::error::AdminError;
use super::strict::{AdminPath, NoParams, PageParams, StrictJson, StrictPage, StrictQuery};
use super::pagination::{Page};
use super::validation;
use super::access::Authed;
use super::{AdminState};


/// The wire shape of a quota bucket's subject: exactly one of `user`
/// (a username, including `"anonymous"`) or `channel_instance` (an id).
/// Both directions (request and response) use the same shape, so it derives
/// both `Deserialize` and `Serialize`; `skip_serializing_if` keeps a
/// response from ever emitting the unused half as an explicit `null`.
#[derive(Debug, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct QuotaSubjectWire {
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel_instance: Option<String>,
}

/// The quota kind named by `value`, or the 400 naming `field`.
fn parse_kind(value: &str, field: &'static str) -> Result<QuotaKind, AdminError> {
    QuotaKind::parse(value).ok_or_else(|| {
        AdminError::bad_request("invalid_kind", "the quota kind is not valid").with_field(field)
    })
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
            kubeclaw_store::rbac::user_id_by_username(pool, username)
                .await
                .map_err(|_| AdminError::internal())?;
        let id = id.ok_or_else(|| {
            AdminError::not_found("no such user").with_field("user")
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
                AdminError::not_found("no such channel instance")
                    .with_field("channel_instance")
            })?;
        Ok(BucketSubject::Channel(channel_instance.clone()))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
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
    Authed { principal, .. }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<PutQuotaRequest>,
) -> Result<(StatusCode, Json<QuotaBucketResponse>), AdminError> {
    if let Some(msg) = validation::quota_subject_error(
        body.subject.user.as_deref(),
        body.subject.channel_instance.as_deref(),
    ) {
        return Err(AdminError::bad_request("invalid_subject", msg).with_field("subject"));
    }
    let kind = parse_kind(&body.kind, "kind")?;
    if let Some(msg) = validation::quota_capacity_error(body.capacity) {
        return Err(AdminError::bad_request("invalid_capacity", msg).with_field("capacity"));
    }
    if let Some(msg) = validation::quota_refill_error(body.refill_per_second) {
        return Err(AdminError::bad_request("invalid_refill", msg).with_field("refill_per_second"));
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
            Ok((
                status,
                Json(load_bucket(&state.pool, &body.subject, kind).await?),
            ))
        }
        Err(_) => Err(AdminError::internal()),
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

/// The stored bucket for a validated (subject, kind); 404 when there is none. The table is small and operator-managed, so this
/// filters the full listing rather than adding a second query shape.
async fn load_bucket(
    pool: &PgPool,
    subject: &QuotaSubjectWire,
    kind: QuotaKind,
) -> Result<QuotaBucketResponse, AdminError> {
    quota::list_buckets(pool)
        .await
        .map_err(|_| AdminError::internal())?
        .into_iter()
        .find(|r| {
            r.kind == kind.as_str()
                && r.principal_username == subject.user
                && r.channel_instance_id == subject.channel_instance
        })
        .map(QuotaBucketResponse::from)
        .ok_or_else(|| AdminError::not_found("no such quota bucket"))
}

/// Maps the item path's `(subject_kind, subject)` onto the wire subject: `user` (a username) or `channel_instance` (an id).
fn path_subject(subject_kind: &str, subject: String) -> Result<QuotaSubjectWire, AdminError> {
    match subject_kind {
        "user" => Ok(QuotaSubjectWire {
            user: Some(subject),
            channel_instance: None,
        }),
        "channel_instance" => Ok(QuotaSubjectWire {
            user: None,
            channel_instance: Some(subject),
        }),
        _ => Err(AdminError::bad_request(
            "invalid_subject_kind",
            "the subject kind must be user or channel_instance",
        )
        .with_field("subject_kind")),
    }
}

/// `GET /admin/quota/:subject_kind/:subject/:kind`: one bucket. 400 for an unknown subject kind or quota kind, 404 when absent.
pub async fn get_quota_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath((subject_kind, subject, kind)): AdminPath<(String, String, String)>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<QuotaBucketResponse>, AdminError> {
    let wire = path_subject(&subject_kind, subject)?;
    let kind = parse_kind(&kind, "kind")?;
    Ok(Json(load_bucket(&state.pool, &wire, kind).await?))
}

/// `GET /admin/quota`: list every bucket. No escalation guard, same
/// reasoning as `list_roles_route` -- a read carries no escalation risk.
pub async fn list_quota_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<QuotaBucketResponse>>, AdminError> {
    let page = q.page().resolve()?;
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

struct DeleteQuota {
    subject: QuotaSubjectWire,
    kind: String,
}

/// `DELETE /admin/quota/:subject_kind/:subject/:kind` (no body; the same subject+kind as `PUT`, `subject_kind` being `user` or
/// `channel_instance`, segments percent-encoded). Removing a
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
    Authed { principal, .. }: Authed,
    AdminPath((subject_kind, subject, kind)): AdminPath<(String, String, String)>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let body = DeleteQuota {
        subject: path_subject(&subject_kind, subject)?,
        kind,
    };

    if let Some(msg) = validation::quota_subject_error(
        body.subject.user.as_deref(),
        body.subject.channel_instance.as_deref(),
    ) {
        return Err(AdminError::bad_request("invalid_subject", msg).with_field("subject"));
    }
    let kind = parse_kind(&body.kind, "kind")?;

    let subject = resolve_subject(&state.pool, &body.subject).await?;

    match quota::delete_bucket(&state.pool, &subject, kind).await {
        Ok(true) => {
            tracing::info!(
                admin = %principal.0, kind = "quota", subject = ?body.subject, quota_kind = %body.kind,
                action = "delete", "admin quota delete"
            );
            Ok(StatusCode::NO_CONTENT)
        }
        // Repeating a delete (or deleting a bucket that never existed: the two cannot be told apart) is `204` too.
        Ok(false) => {
            super::strict::log_absent_delete("DELETE /admin/quotas/:subject_kind/:subject/:kind", &body.kind.to_string());
            Ok(StatusCode::NO_CONTENT)
        }
        Err(_) => Err(AdminError::internal()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_subject_maps_the_two_kinds_and_refuses_anything_else() {
        let u = path_subject("user", "alice".into()).unwrap();
        assert_eq!(
            (u.user.as_deref(), u.channel_instance.as_deref()),
            (Some("alice"), None)
        );
        let c = path_subject("channel_instance", "irc-1".into()).unwrap();
        assert_eq!(
            (c.user.as_deref(), c.channel_instance.as_deref()),
            (None, Some("irc-1"))
        );
        for bad in ["", "User", "group", "principal"] {
            assert!(path_subject(bad, "x".into()).is_err(), "{bad:?}");
        }
    }
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let subject = obj_opt(vec![], vec![("user", string()), ("channel_instance", string())]);
    let put = obj(vec![
        ("subject", subject),
        ("kind", string()),
        ("capacity", number()),
        ("refill_per_second", number()),
    ]);
    const CODES: &[&str] = &["invalid_subject", "invalid_kind", "invalid_capacity", "invalid_refill", "invalid_subject_kind"];
    vec![
        doc("PUT", "/admin/quota", "Set a quota bucket (201 created, 200 replaced).", "quota")
            .body(put)
            .ok(201, r("QuotaBucket"))
            .ok(200, r("QuotaBucket"))
            .errors(CODES),
        doc("GET", "/admin/quota", "List quota buckets.", "quota").paged().ok(200, page(r("QuotaBucket"))),
        doc("GET", "/admin/quota/:subject_kind/:subject/:kind", "One quota bucket.", "quota").ok(200, r("QuotaBucket")).errors(CODES),
        doc("DELETE", "/admin/quota/:subject_kind/:subject/:kind", "Delete a quota bucket (repeatable).", "quota").no_content(204).errors(CODES),
    ]
}
