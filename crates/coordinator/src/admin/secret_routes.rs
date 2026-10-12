//! `GET|POST /admin/secrets`, `PUT|DELETE /admin/secrets/:name` (spec 5.5). Operator-managed SHARED secrets only: a value is
//! written through the broker (`SecretWriter`), its metadata through `secret_meta`; no route ever returns a value (P9). Like
//! `quota_routes.rs` there is no escalation guard: a secret grants no permission, `admin:secrets` is the whole story. Order on every
//! route: auth, grant, request shape, then store/writer. Delete order is backend first, then Postgres (spec 5.6).

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_store::secret_meta::{self, SecretMetaRow, SecretMode};
use kubeclaw_store::PrincipalId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::secrets::check_external_ref;
use crate::secrets::writer::SecretWriteError;

use super::{authenticated_principal, require_admin_grant, AdminJson, AdminState};

const GRANT: &str = "admin:secrets";
/// The 1..=8192 byte bound of a secret value (spec 5.2 uses the same bound for pasted keys).
pub const MAX_SECRET_VALUE_BYTES: usize = 8192;
pub const BACKEND_READ_ONLY: &str = "backend_read_only";
pub const SECRET_STORE_UNAVAILABLE: &str = "secret_store_unavailable";

fn no_body(status: StatusCode) -> (StatusCode, String) {
    (status, String::new())
}

fn internal() -> (StatusCode, String) {
    no_body(StatusCode::INTERNAL_SERVER_ERROR)
}

/// A store error becomes a bare 500 on the wire and an error line in the log (what failed and for which name; never a value).
fn db_err<E: std::fmt::Display>(what: &'static str, name: &str, e: E) -> (StatusCode, String) {
    tracing::error!(error = %e, name = %name, "admin secret route: {what} failed");
    internal()
}

/// The backend accepted a write but the metadata row could not be recorded. The writer is idempotent, so repeating the same
/// request converges; the body says so instead of leaving the operator with an unexplained 500.
pub const STRANDED_BODY: &str = "stored, but metadata was not recorded; retry the same request";

fn stranded<E: std::fmt::Display>(name: &str, version: u64, e: E) -> (StatusCode, String) {
    tracing::error!(error = %e, name = %name, version, "admin secret put: the backend accepted the value but recording its metadata failed");
    (StatusCode::INTERNAL_SERVER_ERROR, STRANDED_BODY.to_string())
}

/// Releases the Postgres session lock on every path. If the request future is dropped mid-flight (client disconnect) the
/// connection still holds the lock, so it is detached and closed rather than returned to the pool.
struct NameLock(Option<sqlx::pool::PoolConnection<sqlx::Postgres>>);

impl Drop for NameLock {
    fn drop(&mut self) {
        if let Some(conn) = self.0.take() {
            drop(conn.detach());
        }
    }
}

/// Serializes every mutation of one secret name (`pg_advisory_lock(hashtext('secret:<name>'))`), so a concurrent register and
/// put cannot leave an external pointer over a managed value. Held on a dedicated pooled connection for the whole operation.
async fn with_name_lock<T>(
    pool: &sqlx::PgPool,
    name: &str,
    work: impl std::future::Future<Output = Result<T, (StatusCode, String)>>,
) -> Result<T, (StatusCode, String)> {
    let mut conn = pool
        .acquire()
        .await
        .map_err(|e| db_err("acquiring the name lock connection", name, e))?;
    sqlx::query("SELECT pg_advisory_lock(hashtext($1))")
        .bind(format!("secret:{name}"))
        .execute(&mut *conn)
        .await
        .map_err(|e| db_err("taking the name lock", name, e))?;
    let mut guard = NameLock(Some(conn));
    let out = work.await;
    let mut conn = guard.0.take().expect("set above");
    let unlocked = sqlx::query("SELECT pg_advisory_unlock(hashtext($1))")
        .bind(format!("secret:{name}"))
        .execute(&mut *conn)
        .await;
    if unlocked.is_ok() {
        drop(conn); // back to the pool, lock released
    } else {
        drop(conn.detach()); // closing the session releases the lock
    }
    out
}

/// `^[a-z0-9][a-z0-9_-]{0,62}$`: safe as a Kubernetes object-name component, a Vault path segment and a metadata key.
pub(crate) fn secret_name_error(name: &str) -> Option<&'static str> {
    let mut chars = name.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let rest_ok =
        chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if name.len() <= 63 && first_ok && rest_ok {
        None
    } else {
        Some("a secret name must match ^[a-z0-9][a-z0-9_-]{0,62}$")
    }
}

/// Maps a writer failure to a status and a FIXED body; detail goes to the log, never the wire (and never a value).
fn write_error(e: &SecretWriteError) -> (StatusCode, String) {
    match e {
        SecretWriteError::ReadOnlyBackend => (StatusCode::CONFLICT, BACKEND_READ_ONLY.to_string()),
        SecretWriteError::Unavailable(detail) => {
            tracing::error!(detail = %detail, "admin secret write failed: the secret store is unavailable");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                SECRET_STORE_UNAVAILABLE.to_string(),
            )
        }
        SecretWriteError::Refused(detail) => {
            tracing::warn!(detail = %detail, "admin secret write refused by the broker");
            (
                StatusCode::BAD_GATEWAY,
                "the broker refused the secret write".to_string(),
            )
        }
    }
}

/// One audit row per mutation (`verb = 'admin'`); the reason names the action and the version, never a value. A failed audit write
/// is logged but does not undo the (already applied, idempotent) mutation.
async fn audit(state: &AdminState, admin: PrincipalId, name: &str, reason: &str) {
    let resource = format!("secret:shared:{name}");
    if let Err(e) = kubeclaw_store::audit::insert_audit(
        &state.pool,
        admin.0,
        "admin",
        &resource,
        "allow",
        reason,
        Some("admin"),
    )
    .await
    {
        tracing::error!(error = %e, resource = %resource, "writing an admin secret audit row failed");
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PutSecretRequest {
    value: Zeroizing<String>,
}

#[derive(Serialize)]
pub(crate) struct SecretWritten {
    name: String,
    version: i64,
}

/// `PUT /admin/secrets/:name` `{value}` -> a managed shared secret. 409 when the name is an external pointer, `backend_read_only` on
/// the `file` backend, 503 `secret_store_unavailable` when the store cannot be reached. Metadata is written only after the backend
/// accepted the value, so a failed write changes nothing.
pub async fn put_secret_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    AdminJson(body): AdminJson<PutSecretRequest>,
) -> Result<Json<SecretWritten>, (StatusCode, String)> {
    let principal = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT)
        .await
        .map_err(no_body)?;
    if let Some(msg) = secret_name_error(&name) {
        return Err((StatusCode::BAD_REQUEST, msg.to_string()));
    }
    if body.value.is_empty() || body.value.len() > MAX_SECRET_VALUE_BYTES {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("a secret value must be 1..={MAX_SECRET_VALUE_BYTES} bytes"),
        ));
    }
    with_name_lock(&state.pool, &name, async {
        let existing = secret_meta::get_secret_meta(&state.pool, None, &name)
            .await
            .map_err(|e| db_err("reading secret metadata", &name, e))?;
        if matches!(&existing, Some(m) if matches!(m.mode, SecretMode::External)) {
            return Err((
                StatusCode::CONFLICT,
                "this name is an external reference; delete it first".to_string(),
            ));
        }
        let version = state
            .secret_writer
            .put(None, &name, body.value.clone(), None)
            .await
            .map_err(|e| write_error(&e))?;
        // From here the backend holds the new value: any failure must say so (and be retryable), not be a bare 500.
        let version_i = i64::try_from(version).map_err(|e| stranded(&name, version, e))?;
        secret_meta::upsert_secret_meta(
            &state.pool,
            &SecretMetaRow {
                owner_user_id: None,
                key: name.clone(),
                mode: SecretMode::Managed,
                external_ref: None,
                version: version_i,
                updated_at: chrono::Utc::now(),
                updated_by: format!("admin:{}", principal.0),
            },
        )
        .await
        .map_err(|e| stranded(&name, version, e))?;
        tracing::info!(admin = %principal.0, kind = "secret", name = %name, action = "put", version = version_i, "admin secret put");
        audit(&state, principal, &name, &format!("put version={version_i}")).await;
        Ok(Json(SecretWritten {
            name: name.clone(),
            version: version_i,
        }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegisterSecretRequest {
    name: String,
    external_ref: String,
}

/// `POST /admin/secrets` `{name, external_ref}` -> an external pointer (never written or deleted by KubeClaw). Updating an existing
/// pointer is allowed; replacing a managed secret is a 409.
pub async fn register_secret_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminJson(body): AdminJson<RegisterSecretRequest>,
) -> Result<(StatusCode, Json<SecretWritten>), (StatusCode, String)> {
    let principal = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT)
        .await
        .map_err(no_body)?;
    if let Some(msg) = secret_name_error(&body.name) {
        return Err((StatusCode::BAD_REQUEST, msg.to_string()));
    }
    check_external_ref(&state.secrets, &body.external_ref)
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg.to_string()))?;
    let name = body.name.clone();
    with_name_lock(&state.pool, &name, async {
        let existing = secret_meta::get_secret_meta(&state.pool, None, &name)
            .await
            .map_err(|e| db_err("reading secret metadata", &name, e))?;
        if matches!(&existing, Some(m) if matches!(m.mode, SecretMode::Managed)) {
            return Err((
                StatusCode::CONFLICT,
                "this name is a managed secret; delete it first".to_string(),
            ));
        }
        let version = existing.as_ref().map(|m| m.version + 1).unwrap_or(1);
        secret_meta::upsert_secret_meta(
            &state.pool,
            &SecretMetaRow {
                owner_user_id: None,
                key: name.clone(),
                mode: SecretMode::External,
                external_ref: Some(body.external_ref.clone()),
                version,
                updated_at: chrono::Utc::now(),
                updated_by: format!("admin:{}", principal.0),
            },
        )
        .await
        .map_err(|e| db_err("recording the external pointer", &name, e))?;
        tracing::info!(admin = %principal.0, kind = "secret", name = %name, action = "register", version, "admin secret register");
        audit(&state, principal, &name, &format!("register version={version}")).await;
        let status = if existing.is_some() {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        };
        Ok((
            status,
            Json(SecretWritten {
                name: name.clone(),
                version,
            }),
        ))
    })
    .await
}

/// `DELETE /admin/secrets/:name`. 404 when unknown; 409 while any service references the secret; a managed secret is deleted from the
/// backend FIRST (a backend failure leaves the metadata row so the call can be retried), an external one only drops the pointer.
pub async fn delete_secret_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let principal = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT)
        .await
        .map_err(no_body)?;
    with_name_lock(&state.pool, &name, async {
        let Some(meta) = secret_meta::get_secret_meta(&state.pool, None, &name)
            .await
            .map_err(|e| db_err("reading secret metadata", &name, e))?
        else {
            return Err(no_body(StatusCode::NOT_FOUND));
        };
        let referencing = secret_meta::services_referencing_shared_secret(&state.pool, &name)
            .await
            .map_err(|e| db_err("looking up referencing services", &name, e))?;
        if !referencing.is_empty() {
            let ids: Vec<String> = referencing.iter().map(|id| id.to_string()).collect();
            return Err((
                StatusCode::CONFLICT,
                format!("referenced by service(s): {}", ids.join(", ")),
            ));
        }
        if matches!(meta.mode, SecretMode::Managed) {
            state
                .secret_writer
                .delete(None, &name)
                .await
                .map_err(|e| write_error(&e))?;
        }
        // The backend value is gone; if this fails the row remains and repeating the delete converges (the delete is idempotent).
        secret_meta::delete_secret_meta(&state.pool, None, &name)
            .await
            .map_err(|e| db_err("deleting secret metadata", &name, e))?;
        tracing::info!(admin = %principal.0, kind = "secret", name = %name, action = "delete", "admin secret delete");
        audit(&state, principal, &name, "delete").await;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Serialize)]
struct SharedSecretView {
    name: String,
    mode: &'static str,
    external_ref: Option<String>,
    version: i64,
    updated_at: String,
    updated_by: String,
}

#[derive(Serialize)]
struct UserSecretCount {
    owner: Uuid,
    username: Option<String>,
    count: usize,
}

#[derive(Serialize)]
pub(crate) struct SecretsListing {
    shared: Vec<SharedSecretView>,
    per_user: Vec<UserSecretCount>,
}

/// `GET /admin/secrets`: metadata only. Shared secrets by name; per-user secrets only as a count per owner (the admin does not see
/// which services a user keyed beyond the count).
pub async fn list_secrets_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
) -> Result<Json<SecretsListing>, StatusCode> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT).await?;
    let rows = secret_meta::list_secret_meta(&state.pool, None)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "admin secret list: reading secret metadata failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    let mut shared = Vec::new();
    let mut counts: BTreeMap<Uuid, usize> = BTreeMap::new();
    for row in rows {
        match row.owner_user_id {
            None => shared.push(SharedSecretView {
                name: row.key,
                mode: match row.mode {
                    SecretMode::Managed => "managed",
                    SecretMode::External => "external",
                },
                external_ref: row.external_ref,
                version: row.version,
                updated_at: row.updated_at.to_rfc3339(),
                updated_by: row.updated_by,
            }),
            Some(owner) => *counts.entry(owner).or_default() += 1,
        }
    }
    shared.sort_by(|a, b| a.name.cmp(&b.name));
    let owners: Vec<Uuid> = counts.keys().copied().collect();
    let names: Vec<(Uuid, String)> =
        sqlx::query_as(r#"SELECT id, username FROM "user" WHERE id = ANY($1)"#)
            .bind(&owners)
            .fetch_all(&state.pool)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "admin secret list: reading user names failed");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
    let per_user = counts
        .into_iter()
        .map(|(owner, count)| UserSecretCount {
            owner,
            username: names
                .iter()
                .find(|(id, _)| *id == owner)
                .map(|(_, u)| u.clone()),
            count,
        })
        .collect();
    Ok(Json(SecretsListing { shared, per_user }))
}

#[cfg(test)]
mod tests {
    use super::secret_name_error;

    #[test]
    fn secret_name_table() {
        for ok in ["a", "acme-key", "a_b-c", "0abc", &"a".repeat(63)] {
            assert_eq!(secret_name_error(ok), None, "{ok}");
        }
        for bad in [
            "",
            "A",
            "-a",
            "_a",
            "a.b",
            "a b",
            "a/b",
            "é",
            &"a".repeat(64),
        ] {
            assert!(secret_name_error(bad).is_some(), "{bad:?}");
        }
    }
}
