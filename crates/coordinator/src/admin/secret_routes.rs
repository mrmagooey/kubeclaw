//! `GET|POST /admin/secrets`, `GET|PUT|DELETE /admin/secrets/:name` (spec 5.5). Operator-managed SHARED secrets only: a value is
//! written through the broker (`SecretWriter`), its metadata through `secret_meta`; no route ever returns a value (P9). Like
//! `quota_routes.rs` there is no escalation guard: a secret grants no permission, `admin:secrets` is the whole story. Order on every
//! route: auth, grant, request shape, then store/writer. Delete order is backend first, then Postgres (spec 5.6).

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use kubeclaw_store::secret_meta::{self, SecretMetaRow, SecretMode};
use kubeclaw_store::PrincipalId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::secrets::check_external_ref;
use crate::secrets::writer::SecretWriteError;

use super::error::AdminError;
use super::timefmt;
use super::userref::{actor_user, UserRefs};
use super::strict::{AdminPath, NoParams, StrictJson, StrictPage, StrictQuery, strict_page};
use super::pagination::{Page};
use super::access::Authed;
use super::{AdminState};

/// The 1..=8192 byte bound of a secret value (spec 5.2 uses the same bound for pasted keys).
pub const MAX_SECRET_VALUE_BYTES: usize = 8192;
pub const BACKEND_READ_ONLY: &str = "backend_read_only";
/// The message of the `backend_read_only` 409: says which setting to change.
pub const BACKEND_READ_ONLY_MSG: &str = "this deployment's secret backend is read-only (KUBECLAW_SECRET_BACKEND=file); set KUBECLAW_SECRET_BACKEND to kubernetes or vault to store secret values, or register an external reference instead";
pub const SECRET_STORE_UNAVAILABLE: &str = "secret_store_unavailable";

fn internal() -> AdminError {
    AdminError::internal()
}

/// A store error becomes a bare 500 on the wire and an error line in the log (what failed and for which name; never a value).
fn db_err<E: std::fmt::Display>(what: &'static str, name: &str, e: E) -> AdminError {
    tracing::error!(error = %e, name = %name, "admin secret route: {what} failed");
    internal()
}

/// The backend accepted a write but the metadata row could not be recorded. The writer is idempotent, so repeating the same
/// request converges; the body says so instead of leaving the operator with an unexplained 500.
const EXTERNAL_NAME_MSG: &str = "this name is registered as an external reference; delete it first";

/// A service started referencing the secret while its backend value was being deleted: the value IS gone, the row is kept.
pub const RACED_BODY: &str = "a service started using this secret while it was being deleted; the backend value was already deleted and must be set again";

pub const STRANDED_BODY: &str = "stored, but metadata was not recorded; retry the same request";

fn stranded<E: std::fmt::Display>(name: &str, version: u64, e: E) -> AdminError {
    tracing::error!(error = %e, name = %name, version, "admin secret put: the backend accepted the value but recording its metadata failed");
    AdminError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "metadata_not_recorded",
        STRANDED_BODY,
    )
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
fn write_error(e: &SecretWriteError) -> AdminError {
    match e {
        SecretWriteError::ReadOnlyBackend => {
            AdminError::conflict(BACKEND_READ_ONLY, BACKEND_READ_ONLY_MSG)
        }
        SecretWriteError::Unavailable(detail) => {
            tracing::error!(detail = %detail, "admin secret write failed: the secret store is unavailable");
            AdminError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                SECRET_STORE_UNAVAILABLE,
                "the secret store is unavailable; try again shortly",
            )
        }
        SecretWriteError::Refused(detail) => {
            tracing::warn!(detail = %detail, "admin secret write refused by the broker");
            AdminError::new(
                StatusCode::BAD_GATEWAY,
                "broker_refused",
                "the broker refused the secret write",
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

/// `PUT /admin/secrets/:name` `{value}` -> a managed shared secret. 409 when the name is an external pointer, `backend_read_only` on
/// the `file` backend, 503 `secret_store_unavailable` when the store cannot be reached. Metadata is written only after the backend
/// accepted the value, so a failed write changes nothing.
pub async fn put_secret_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<PutSecretRequest>,
) -> Result<(StatusCode, Json<SharedSecretView>), AdminError> {
    if let Some(msg) = secret_name_error(&name) {
        return Err(AdminError::bad_request("invalid_name", msg).with_field("name"));
    }
    if body.value.is_empty() || body.value.len() > MAX_SECRET_VALUE_BYTES {
        return Err(AdminError::bad_request(
            "invalid_value",
            format!("a secret value must be 1..={MAX_SECRET_VALUE_BYTES} bytes"),
        )
        .with_field("value"));
    }
    let existing = secret_meta::get_secret_meta(&state.pool, None, &name)
        .await
        .map_err(|e| db_err("reading secret metadata", &name, e))?;
    if matches!(&existing, Some(m) if matches!(m.mode, SecretMode::External)) {
        return Err(AdminError::conflict("external_name", EXTERNAL_NAME_MSG));
    }
    let version = state
        .secret_writer
        .put(None, &name, body.value.clone(), None)
        .await
        .map_err(|e| write_error(&e))?;
    // From here the backend holds the new value: any failure must say so (and be retryable), not be a bare 500.
    let version_i = i64::try_from(version).map_err(|e| stranded(&name, version, e))?;
    // The conditional upsert is the race backstop for the pre-check above: it writes only over a managed row or a new name.
    let updated_at = chrono::Utc::now();
    let recorded = secret_meta::upsert_managed_secret_meta(
        &state.pool,
        &SecretMetaRow {
            owner_user_id: None,
            key: name.clone(),
            mode: SecretMode::Managed,
            external_ref: None,
            version: version_i,
            updated_at,
            updated_by: format!("admin:{}", principal.0),
        },
    )
    .await
    .map_err(|e| stranded(&name, version, e))?;
    if !recorded {
        tracing::warn!(name = %name, "admin secret put: the name was registered as an external reference while the write was in flight; the managed backend value may now be orphaned");
        return Err(AdminError::conflict("external_name", EXTERNAL_NAME_MSG));
    }
    tracing::info!(admin = %principal.0, kind = "secret", name = %name, action = "put", version = version_i, "admin secret put");
    audit(
        &state,
        principal,
        &name,
        &format!("put version={version_i}"),
    )
    .await;
    // `201` when the name is new, `200` when a managed value was replaced (a PUT is a create-or-replace).
    let status = if existing.is_none() { StatusCode::CREATED } else { StatusCode::OK };
    Ok((
        status,
        Json(SharedSecretView {
            kind: "shared",
            name,
            mode: "managed",
            external_ref: None,
            version: version_i,
            updated_at: timefmt::rfc3339(updated_at),
            updated_by: UserRefs::load(&state.pool, vec![principal.0]).await?.get(principal.0),
        }),
    ))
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
    Authed { principal, .. }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<RegisterSecretRequest>,
) -> Result<(StatusCode, Json<SharedSecretView>), AdminError> {
    if let Some(msg) = secret_name_error(&body.name) {
        return Err(AdminError::bad_request("invalid_name", msg).with_field("name"));
    }
    check_external_ref(&state.secrets, &body.external_ref).map_err(|msg| {
        AdminError::bad_request("invalid_external_ref", msg).with_field("external_ref")
    })?;
    // One atomic statement: a new name or an existing external pointer is written; a managed secret owns the name -> 409.
    let Some((created, version)) = secret_meta::upsert_external_secret_meta(
        &state.pool,
        &body.name,
        &body.external_ref,
        &format!("admin:{}", principal.0),
    )
    .await
    .map_err(|e| db_err("recording the external pointer", &body.name, e))?
    else {
        return Err(AdminError::conflict(
            "managed_name",
            "this name is a managed secret; delete it first",
        ));
    };
    tracing::info!(admin = %principal.0, kind = "secret", name = %body.name, action = "register", version, "admin secret register");
    audit(
        &state,
        principal,
        &body.name,
        &format!("register version={version}"),
    )
    .await;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        Json(SharedSecretView {
            kind: "shared",
            name: body.name,
            mode: "external",
            external_ref: Some(body.external_ref),
            version,
            updated_at: timefmt::rfc3339(chrono::Utc::now()),
            updated_by: UserRefs::load(&state.pool, vec![principal.0]).await?.get(principal.0),
        }),
    ))
}

fn referenced_conflict(ids: &[Uuid]) -> AdminError {
    let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
    AdminError::conflict(
        "secret_referenced",
        format!("referenced by service(s): {}", ids.join(", ")),
    )
}

/// `DELETE /admin/secrets/:name`. 404 when unknown; 409 while any service references the secret; a managed secret is deleted from the
/// backend FIRST (a backend failure leaves the metadata row so the call can be retried), an external one only drops the pointer.
pub async fn delete_secret_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let Some(meta) = secret_meta::get_secret_meta(&state.pool, None, &name)
        .await
        .map_err(|e| db_err("reading secret metadata", &name, e))?
    else {
        // Repeating a delete (or deleting a name that never existed: the two cannot be told apart) is `204` too.
        super::strict::log_absent_delete("DELETE /admin/secrets/:name", &name);
        return Ok(StatusCode::NO_CONTENT);
    };
    // Lock the secret's row (FOR UPDATE) so a concurrent `service add --secret` either lands first (and is seen here) or fails
    // with "unknown shared secret"; one short single-connection transaction, nothing held across the backend call below.
    let referencing = secret_meta::lock_shared_secret_refs(&state.pool, &name, false)
        .await
        .map_err(|e| db_err("looking up referencing services", &name, e))?;
    if !referencing.is_empty() {
        return Err(referenced_conflict(&referencing));
    }
    if matches!(meta.mode, SecretMode::Managed) {
        state
            .secret_writer
            .delete(None, &name)
            .await
            .map_err(|e| write_error(&e))?;
    }
    // The backend value is gone. Re-check under the lock and drop the row in the same transaction: a service created during the
    // backend call (it holds FOR SHARE until commit) is seen here and keeps the row. If this fails the row remains and repeating
    // the delete converges (the delete is idempotent).
    let referencing = secret_meta::lock_shared_secret_refs(&state.pool, &name, true)
        .await
        .map_err(|e| db_err("deleting secret metadata", &name, e))?;
    if !referencing.is_empty() {
        tracing::warn!(name = %name, "admin secret delete: a service started referencing the secret while its backend value was being deleted; metadata kept, re-put the value");
        return Err(AdminError::conflict("raced_with_service", RACED_BODY));
    }
    tracing::info!(admin = %principal.0, kind = "secret", name = %name, action = "delete", "admin secret delete");
    audit(&state, principal, &name, "delete").await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
pub(crate) struct SharedSecretView {
    kind: &'static str,
    name: String,
    mode: &'static str,
    external_ref: Option<String>,
    version: i64,
    updated_at: String,
    /// The user reference of the operator who wrote it, or `null` when the writer is not a user.
    updated_by: serde_json::Value,
}

#[derive(Serialize)]
pub(crate) struct UserSecretCount {
    kind: &'static str,
    /// The user reference of the owner.
    user: serde_json::Value,
    #[serde(skip)]
    owner: Uuid,
    count: usize,
}

/// One list entry: a shared secret (`kind: "shared"`) or one owner's secret count (`kind: "per_user"`).
#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum SecretEntry {
    Shared(SharedSecretView),
    PerUser(UserSecretCount),
}

impl SecretEntry {
    fn key(&self) -> Vec<String> {
        match self {
            SecretEntry::Shared(s) => vec!["shared".into(), s.name.clone()],
            SecretEntry::PerUser(u) => vec!["user".into(), u.owner.to_string()],
        }
    }
}

/// `GET /admin/secrets/:name`: one shared secret's metadata (never its value). 404 unknown. Per-user keys have no item URL: the
/// admin sees only a per-owner count in the list (the keys belong to the user).
pub async fn get_secret_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<SharedSecretView>, AdminError> {
    let row = secret_meta::get_secret_meta(&state.pool, None, &name)
        .await
        .map_err(|e| db_err("reading secret metadata", &name, e))?
        .ok_or_else(|| AdminError::not_found("no such secret"))?;
    let users = UserRefs::load(&state.pool, actor_user(&row.updated_by).into_iter().collect()).await?;
    Ok(Json(shared_view(row, &users)))
}

fn shared_view(row: SecretMetaRow, users: &UserRefs) -> SharedSecretView {
    SharedSecretView {
        kind: "shared",
        name: row.key,
        mode: match row.mode {
            SecretMode::Managed => "managed",
            SecretMode::External => "external",
        },
        external_ref: row.external_ref,
        version: row.version,
        updated_at: timefmt::rfc3339(row.updated_at),
        updated_by: users.actor(Some(&row.updated_by)),
    }
}

/// The `kind` filter of `GET /admin/secrets`; `limit`/`cursor` arrive through a second extractor (`PageQuery`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListSecretsQuery {
    kind: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListSecretsQuery);

/// Which entries `GET /admin/secrets` keeps; `All` (no `kind`) is the original mixed list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KindFilter {
    All,
    Shared,
    PerUser,
}

impl KindFilter {
    fn parse(kind: Option<&str>) -> Result<Self, AdminError> {
        match kind {
            None => Ok(Self::All),
            Some("shared") => Ok(Self::Shared),
            Some("per_user") => Ok(Self::PerUser),
            Some(_) => Err(AdminError::bad_request(
                "invalid_kind",
                "kind must be `shared` or `per_user`",
            )
            .with_field("kind")),
        }
    }
}

/// `GET /admin/secrets`: metadata only. Shared secrets by name (`kind: "shared"`); per-user secrets only as a count per
/// owner (`kind: "per_user"`; the admin does not see which services a user keyed beyond the count). Shared entries sort
/// first. `?kind=shared|per_user` keeps one kind (anything else is 400 `invalid_kind`). A cursor is a position in the one
/// key order (`shared` keys sort before `user` keys), so it works under any filter and never surfaces a wrong-kind entry; a
/// per-user cursor under `kind=shared` simply yields an empty last page.
pub async fn list_secrets_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(query): StrictQuery<ListSecretsQuery>,
) -> Result<Json<Page<SecretEntry>>, AdminError> {
    let kind = KindFilter::parse(query.kind.as_deref())?;
    let page = query.page().resolve()?;
    let rows = secret_meta::list_secret_meta(&state.pool, None)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "admin secret list: reading secret metadata failed");
            AdminError::internal()
        })?;
    let mut shared = Vec::new();
    let mut counts: BTreeMap<Uuid, usize> = BTreeMap::new();
    for row in rows {
        match row.owner_user_id {
            None if kind != KindFilter::PerUser => shared.push(row),
            None => {}
            Some(_) if kind == KindFilter::Shared => {}
            Some(owner) => *counts.entry(owner).or_default() += 1,
        }
    }
    let mut ids: Vec<Uuid> = counts.keys().copied().collect();
    ids.extend(shared.iter().filter_map(|r| actor_user(&r.updated_by)));
    let users = UserRefs::load(&state.pool, ids).await?;
    let per_user = counts
        .into_iter()
        .map(|(owner, count)| UserSecretCount {
            kind: "per_user",
            user: users.get(owner),
            owner,
            count,
        })
        .collect::<Vec<_>>();
    let entries: Vec<SecretEntry> = shared
        .into_iter()
        .map(|r| SecretEntry::Shared(shared_view(r, &users)))
        .chain(per_user.into_iter().map(SecretEntry::PerUser))
        .collect();
    Ok(Json(Page::from_all(entries, &page, SecretEntry::key)))
}

/// The declarations of these routes. No route returns a value.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const WRITE: &[&str] = &["invalid_name", "invalid_value", "external_name", "backend_read_only", "secret_store_unavailable", "metadata_not_recorded", "broker_refused"];
    vec![
        doc("GET", "/admin/secrets", "List secret metadata: shared secrets by name, then one count per user who holds per-user keys.", "secrets")
            .paged()
            .query("kind", enum_of(&["shared", "per_user"]), "Only entries of this kind.")
            .ok(200, page(one_of(vec![r("SharedSecret"), r("UserSecretCount")])))
            .errors(&["invalid_kind"]),
        doc("POST", "/admin/secrets", "Register (or update) a pointer to a secret held elsewhere.", "secrets")
            .body(obj(vec![("name", string()), ("external_ref", string())]))
            .ok(201, r("SharedSecret"))
            .ok(200, r("SharedSecret"))
            .errors(&["invalid_name", "invalid_external_ref", "managed_name"]),
        doc("GET", "/admin/secrets/:name", "One shared secret's metadata.", "secrets").ok(200, r("SharedSecret")),
        doc("PUT", "/admin/secrets/:name", "Store a managed secret value (201 created, 200 replaced).", "secrets")
            .body(obj(vec![("value", string())]))
            .ok(201, r("SharedSecret"))
            .ok(200, r("SharedSecret"))
            .errors(WRITE),
        doc("DELETE", "/admin/secrets/:name", "Delete a secret (repeatable; refused while a service references it).", "secrets")
            .no_content(204)
            .errors(&["secret_referenced", "raced_with_service", "backend_read_only", "secret_store_unavailable", "broker_refused"]),
    ]
}

#[cfg(test)]
mod tests {
    use super::{secret_name_error, KindFilter};

    #[test]
    fn kind_filter_parses_the_two_kinds_and_absent_and_refuses_the_rest() {
        assert_eq!(KindFilter::parse(None).unwrap(), KindFilter::All);
        assert_eq!(
            KindFilter::parse(Some("shared")).unwrap(),
            KindFilter::Shared
        );
        assert_eq!(
            KindFilter::parse(Some("per_user")).unwrap(),
            KindFilter::PerUser
        );
        for bad in [
            "",
            "Shared",
            "per-user",
            "user",
            "all",
            "shared,per_user",
            " shared",
        ] {
            assert!(KindFilter::parse(Some(bad)).is_err(), "{bad:?}");
        }
    }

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
