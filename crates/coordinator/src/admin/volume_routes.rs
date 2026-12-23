//! `GET /admin/volumes`, `PUT|GET|DELETE /admin/volumes/:name`, `GET|DELETE /admin/volumes/:name/instances` and
//! `DELETE /admin/volumes/:name/instances/:id` (docs/specs/2026-11-26-v2-managed-volumes.md V3, V14). Permission `admin:volumes` (read for
//! GET, admin for the rest). Also the `volumes` declaration rules of tool and sandbox manifests (V4, V16): [`check_decls`] (no database)
//! and [`resolve_decls`] (class lookup, deployment read-only).

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_policy::Verb;
use kubeclaw_store::volume::{
    self, ClassDeleteError, ClassPutError, ClassPutOutcome, VolumeClass, VolumeDecl, VolumeRow,
};
use serde_json::json;
use uuid::Uuid;

use super::error::AdminError;
use super::manifest_error::name_mismatch;
use super::strict::{AdminPath, NoParams, PageParams, StrictJson, StrictPage, StrictQuery, from_value_as};
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::access::Authed;
use super::{require_admin_grant, AdminState};

pub const RESOURCE: &str = "admin:volumes";

/// The default `idle_days` of a principal or conversation class (V3).
pub const DEFAULT_IDLE_DAYS: u32 = 30;
pub const MIN_SIZE_MIB: u64 = 64;
/// The most `volumes` a manifest may declare (V4).
pub const MAX_DECLS: usize = 4;
/// The longest mount path (bytes).
pub const MAX_PATH_BYTES: usize = 255;

/// The label a coordinator-created PVC carries; an operator claim carrying it is refused (V3).
pub const VOLUME_LABEL: &str = "kubeclaw.io/volume";

pub(crate) fn invalid(field: &str, message: impl Into<String>) -> AdminError {
    AdminError::bad_request("invalid_volume", message).with_field(field)
}

/// The class name shape (the sandbox name regex).
pub fn is_class_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 40
        && b[0].is_ascii_alphanumeric()
        && b[b.len() - 1].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

// ---------- manifest declarations ----------

/// Paths a mount may be neither equal to nor under (V4): scratch, shared memory, the exec install, the token files, the workspace and
/// the pseudo filesystems. `/work` is added for tools; a sandbox may use `/work` exactly.
fn reserved_prefixes() -> Vec<&'static str> {
    // `/var/run/kubeclaw/{token,delegation,identity}` live under one directory; `/run` is the same directory on most images.
    let token_dir = crate::jobs::TOOL_TOKEN_MOUNT_PATH
        .rsplit_once('/')
        .map(|(d, _)| d)
        .unwrap_or("/var/run/kubeclaw");
    let mut v = vec![
        "/tmp",
        "/dev",
        "/proc",
        "/sys",
        "/.kubeclaw",
        "/workspace",
        "/run/kubeclaw",
    ];
    v.push(token_dir);
    v
}

fn is_under(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Shape and conflicts of a `volumes` list that need no database (V4): count, class names, path rules, distinct classes and paths.
/// `sandbox` lets `/work` through exactly. Returns the first problem as `(field, message)`.
pub fn check_decls(decls: &[VolumeDecl], sandbox: bool) -> Result<(), (String, String)> {
    let err = |i: usize, f: &str, m: String| Err((format!("volumes[{i}].{f}"), m));
    if decls.len() > MAX_DECLS {
        return Err((
            "volumes".into(),
            format!(
                "volumes lists {} entries; at most {MAX_DECLS} are allowed",
                decls.len()
            ),
        ));
    }
    let reserved = reserved_prefixes();
    for (i, d) in decls.iter().enumerate() {
        if !is_class_name(&d.class) {
            return err(
                i,
                "class",
                "class is not a valid volume class name".into(),
            );
        }
        if d.path == "/" {
            return err(i, "path", "path must not be \"/\"".into());
        }
        if !super::sandbox_routes::is_command_path(&d.path) {
            return err(
                i,
                "path",
                "path must be absolute and normalised: no whitespace, control or invisible characters, trailing slash, or empty, `.` or `..` segment".into(),
            );
        }
        if d.path.len() > MAX_PATH_BYTES {
            return err(i, "path", format!("path is {} bytes; at most {MAX_PATH_BYTES} are allowed", d.path.len()));
        }
        if let Some(r) = reserved.iter().find(|r| r.strip_prefix(d.path.as_str()).is_some_and(|rest| rest.starts_with('/'))) {
            return err(i, "path", format!("path is a parent of {r}, which the Job already uses"));
        }
        if let Some(r) = reserved.iter().find(|r| is_under(&d.path, r)) {
            return err(
                i,
                "path",
                format!("path is equal to or under {r}, which the Job already uses"),
            );
        }
        if is_under(&d.path, "/work") && !(sandbox && d.path == "/work") {
            let why = if sandbox {
                "a sandbox may use /work exactly, not a path under it"
            } else {
                "/work is the sandbox work directory"
            };
            return err(
                i,
                "path",
                format!("path is not allowed: {why}"),
            );
        }
        for (j, o) in decls.iter().enumerate().take(i) {
            if o.class == d.class {
                return err(
                    i,
                    "class",
                    format!("class is listed twice (volumes[{j}] and volumes[{i}])"),
                );
            }
            if o.path == d.path {
                return err(
                    i,
                    "path",
                    format!("path is listed twice (volumes[{j}] and volumes[{i}])"),
                );
            }
        }
    }
    Ok(())
}

/// Class-aware rules (V4, V16), after [`check_decls`]: every class is registered; a deployment class is mounted read-only (an explicit
/// `read_only: false` is refused, the stored form says `true`); a `parallel_safe` tool may not mount a writable volume. Returns the
/// normalised list.
pub fn resolve_decls(
    decls: &[VolumeDecl],
    classes: &[VolumeClass],
    parallel_safe: bool,
) -> Result<Vec<VolumeDecl>, (String, String)> {
    let mut out = Vec::with_capacity(decls.len());
    for (i, d) in decls.iter().enumerate() {
        let Some(c) = classes.iter().find(|c| c.name == d.class) else {
            return Err((
                format!("volumes[{i}].class"),
                "the volume class is not registered; register it with PUT /admin/volumes/<name>".to_string(),
            ));
        };
        let mut d = d.clone();
        if c.scope == "deployment" {
            if d.read_only == Some(false) {
                return Err((
                    format!("volumes[{i}].read_only"),
                    "the class is a deployment class, which is always mounted read-only; remove read_only or set it true".to_string(),
                ));
            }
            d.read_only = Some(true);
        } else if parallel_safe && d.read_only != Some(true) {
            return Err((
                format!("volumes[{i}].read_only"),
                "a parallel_safe tool may not mount a writable volume (two parallel calls would wait on each other); set read_only true or drop parallel_safe".to_string(),
            ));
        }
        out.push(d);
    }
    Ok(out)
}

/// `(class, scope)` of the classes a manifest was validated against: the store re-checks them under the class lock.
pub fn scopes_of(classes: &[VolumeClass]) -> Vec<(String, String)> {
    classes.iter().map(|c| (c.name.clone(), c.scope.clone())).collect()
}

/// Maps a guarded manifest put's refusal to the admin error, shared by the tool and sandbox routes.
pub fn put_error(e: kubeclaw_store::registry::PutToolError, what: &str) -> AdminError {
    use kubeclaw_store::registry::PutToolError as E;
    match e {
        E::NeedsVolumesAdmin(_) => AdminError::forbidden(RESOURCE, Verb::Admin),
        E::UnknownVolumeClass(_) => invalid("volumes", "a volume class is not registered"),
        E::ScopeChanged(_) => invalid("volumes", "a volume class changed while the manifest was checked; retry"),
        E::Db(e) => {
            tracing::error!(error = %e, "{what} put failed");
            AdminError::internal()
        }
    }
}

/// The classes a manifest names that exist, for [`resolve_decls`].
pub async fn load_classes(
    pool: &sqlx::PgPool,
    decls: &[VolumeDecl],
) -> Result<Vec<VolumeClass>, AdminError> {
    if decls.is_empty() {
        return Ok(Vec::new());
    }
    volume::classes_named(pool, &volume::declared_classes(decls))
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "volume class lookup failed");
            AdminError::internal()
        })
}

/// Whether the caller may name volume classes a stored manifest did not (V4): `admin` on `admin:volumes`. A refusal is `false`, never an
/// error; the store compares with the pre-image inside the manifest's locked transaction and turns a `false` into
/// `NeedsVolumesAdmin`.
pub async fn may_add_classes(
    state: &AdminState,
    principal: kubeclaw_store::PrincipalId,
) -> Result<bool, AdminError> {
    match require_admin_grant(state.policy.as_ref(), principal, RESOURCE, Verb::Admin).await {
        Ok(()) => Ok(true),
        Err(e) if e.status == StatusCode::FORBIDDEN => Ok(false),
        Err(e) => Err(e),
    }
}

// ---------- class routes ----------

/// The most a task class may keep a volume after its task ended.
pub const MAX_RETAIN_SECONDS: u32 = 86_400;

/// The scope-dependent lifetime fields of a class that owns storage: a task class keeps a volume `retain_seconds` after its task and
/// has no `idle_days`; the other scopes lapse by `idle_days` (defaulted) and have no `retain_seconds`.
fn check_retention(c: &mut VolumeClass) -> Result<(), AdminError> {
    if c.scope == "task" {
        if c.idle_days.is_some() {
            return Err(invalid("idle_days", "a task class takes no idle_days: its volumes live as long as their task"));
        }
        if c.retain_seconds > MAX_RETAIN_SECONDS {
            return Err(invalid("retain_seconds", format!("retain_seconds must be between 0 and {MAX_RETAIN_SECONDS}")));
        }
        return Ok(());
    }
    if c.retain_seconds != 0 {
        return Err(invalid("retain_seconds", "retain_seconds is only for a task class"));
    }
    match c.idle_days {
        None => c.idle_days = Some(DEFAULT_IDLE_DAYS),
        Some(d) if !(1..=365).contains(&d) => return Err(invalid("idle_days", "idle_days must be between 1 and 365")),
        Some(_) => {}
    }
    Ok(())
}

fn validate_class(body: &serde_json::Value, ceiling: u64) -> Result<VolumeClass, AdminError> {
    let mut c: VolumeClass = from_value_as("invalid_volume", body)?;
    if !is_class_name(&c.name) {
        return Err(invalid("name", "name must be 1-40 characters of a-z, 0-9, `_` and `-`, starting and ending with a letter or digit"));
    }
    if !volume::SCOPES.contains(&c.scope.as_str()) {
        return Err(invalid(
            "scope",
            "scope must be \"deployment\", \"principal\", \"conversation\" or \"task\"",
        ));
    }
    if c.description.chars().count() > 1000 {
        return Err(invalid(
            "description",
            "description must be at most 1000 characters",
        ));
    }
    if c.storage_class
        .as_deref()
        .is_some_and(|s| !super::sandbox_routes::is_dns1123_subdomain(s))
    {
        return Err(invalid(
            "storage_class",
            "storage_class must be a DNS-1123 subdomain (a StorageClass name)",
        ));
    }
    if c.scope == "deployment" {
        let Some(claim) = c.claim.as_deref() else {
            return Err(invalid("claim", "a deployment class requires claim: the name of the operator's existing PersistentVolumeClaim"));
        };
        if !super::sandbox_routes::is_dns1123_subdomain(claim) {
            return Err(invalid(
                "claim",
                "claim is not a valid PersistentVolumeClaim name",
            ));
        }
        if claim.starts_with("kc-vol-") {
            return Err(invalid("claim", "claim must not start with \"kc-vol-\": that prefix is reserved for volumes the coordinator creates"));
        }
        for (field, set) in [
            ("size_mib", c.size_mib.is_some()),
            ("storage_class", c.storage_class.is_some()),
            ("idle_days", c.idle_days.is_some()),
            ("retain_seconds", c.retain_seconds != 0),
        ] {
            if set {
                return Err(invalid(
                    field,
                    format!(
                        "a deployment class takes no {field}: it mounts the operator's own claim"
                    ),
                ));
            }
        }
    } else {
        if c.claim.is_some() {
            return Err(invalid("claim", "claim is only for a deployment class"));
        }
        let Some(size) = c.size_mib else {
            return Err(invalid("size_mib", "size_mib is required"));
        };
        if !(MIN_SIZE_MIB..=ceiling).contains(&u64::from(size)) {
            return Err(invalid("size_mib", format!("size_mib must be between {MIN_SIZE_MIB} and the operator ceiling {ceiling}")));
        }
        check_retention(&mut c)?;
    }
    Ok(c)
}

/// V3: the operator's claim exists, can be mounted by concurrent pods and is not one of ours. Fail closed without a runner.
async fn check_claim(state: &AdminState, claim: &str) -> Result<(), AdminError> {
    let unavailable = || {
        AdminError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "volumes_unavailable",
            "the coordinator cannot reach Kubernetes to check the claim (managed volumes are not available here); try again later",
        )
        .with_field("claim")
    };
    let Some(jobs) = &state.jobs else {
        return Err(unavailable());
    };
    let info = match jobs.volume_claim_info(claim).await {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!(error = %e, claim, "volume claim lookup failed");
            return Err(unavailable());
        }
    };
    let Some(info) = info else {
        return Err(invalid(
            "claim",
            "claim names no PersistentVolumeClaim in the coordinator's namespace",
        ));
    };
    if !info
        .access_modes
        .iter()
        .any(|m| m == "ReadOnlyMany" || m == "ReadWriteMany")
    {
        return Err(invalid(
            "claim",
            format!("the claim has access modes {:?}; a deployment class needs ReadOnlyMany or ReadWriteMany (a ReadWriteOnce claim cannot be mounted by concurrent pods)", info.access_modes),
        ));
    }
    if info.labels.contains_key(VOLUME_LABEL) {
        return Err(invalid("claim", format!("the claim carries the {VOLUME_LABEL} label: it is a coordinator-managed volume, not an operator claim")));
    }
    Ok(())
}

pub async fn put_volume_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<serde_json::Value>,
) -> Result<Response, AdminError> {
    let class = validate_class(&body, state.volume_max_mib)?;
    if class.name != name {
        return Err(name_mismatch("name"));
    }
    if let Some(claim) = &class.claim {
        check_claim(&state, claim).await?;
    }
    let outcome = match volume::put_class(&state.pool, &class).await {
        Ok(o) => o,
        Err(ClassPutError::Immutable { field, instances }) => {
            return Err(AdminError::conflict(
                "volume_immutable",
                format!("{field} cannot change while the class has {instances} instance(s); delete them first (DELETE /admin/volumes/{name}/instances)"),
            )
            .with_field(field));
        }
        Err(ClassPutError::Db(e)) => {
            tracing::error!(error = %e, "volume class put failed");
            return Err(AdminError::internal());
        }
    };
    let status = match outcome {
        ClassPutOutcome::Created => StatusCode::CREATED,
        ClassPutOutcome::Updated => StatusCode::OK,
    };
    tracing::info!(
        admin = %principal.0, kind = "volume", name = %class.name, action = "put",
        outcome = if status == StatusCode::CREATED { "created" } else { "updated" },
        scope = %class.scope, size_mib = ?class.size_mib, claim = ?class.claim, "admin volume class put"
    );
    let stored = volume::get_class(&state.pool, &class.name)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(AdminError::internal)?;
    Ok((status, Json(stored)).into_response())
}

pub async fn get_volume_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<VolumeClass>, AdminError> {
    volume::get_class(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?
        .map(Json)
        .ok_or_else(|| AdminError::not_found("no such volume class"))
}

pub async fn list_volumes_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<VolumeClass>>, AdminError> {
    let page = q.page().resolve()?;
    let all = volume::list_classes(&state.pool)
        .await
        .map_err(|_| AdminError::internal())?;
    Ok(Json(Page::from_all(all, &page, |c| vec![c.name.clone()])))
}

pub async fn delete_volume_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    match volume::delete_class(&state.pool, &name).await {
        Ok(true) => {
            tracing::info!(admin = %principal.0, kind = "volume", name = %name, action = "delete", "admin volume class delete");
            Ok(StatusCode::NO_CONTENT)
        }
        // Repeating a delete (or deleting a name that never existed: the two cannot be told apart) is `204` too.
        Ok(false) => {
            super::strict::log_absent_delete("DELETE /admin/volumes/:name", &name);
            Ok(StatusCode::NO_CONTENT)
        }
        Err(ClassDeleteError::Referenced(by)) => Err(AdminError::conflict(
            "volume_in_use",
            format!("the class is named by {}; remove it from their volumes first", by.join(", ")),
        )),
        Err(ClassDeleteError::HasInstances(n)) => Err(AdminError::conflict(
            "volume_has_instances",
            format!("the class has {n} instance(s); delete them first (DELETE /admin/volumes/{name}/instances) and wait until their PVCs are gone"),
        )),
        Err(ClassDeleteError::Db(e)) => {
            tracing::error!(error = %e, "volume class delete failed");
            Err(AdminError::internal())
        }
    }
}

// ---------- orphan PVCs and the post-restore hold (docs/specs/2026-12-01-v2-data-governance.md 9.4) ----------

fn volumes_unavailable() -> AdminError {
    AdminError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "volumes_unavailable",
        "this coordinator cannot list or delete PVCs (managed volumes are not available here); the hold is unchanged",
    )
}

fn kubernetes_unavailable() -> AdminError {
    AdminError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "kubernetes_unavailable",
        "listing the managed volume PVCs failed; try again later (the hold is unchanged)",
    )
}

/// The orphan candidates as the sweep sees them (`volume_sweep::orphans`), or the answer to send instead.
#[allow(clippy::result_large_err)]
async fn current_orphans(state: &AdminState) -> Result<Vec<crate::jobs::ManagedPvc>, AdminError> {
    let jobs = match &state.jobs {
        Some(j) if j.volume_available() => j.clone(),
        _ => return Err(volumes_unavailable()),
    };
    crate::task::volume_sweep::orphans(&state.pool, jobs.as_ref()).await.map_err(|e| {
        tracing::warn!(error = ?e, "listing the orphan managed volume PVCs failed");
        kubernetes_unavailable()
    })
}

#[allow(clippy::result_large_err)]
async fn read_hold(state: &AdminState) -> Result<Option<volume::RestoreMarker>, AdminError> {
    volume::restore_hold(&state.pool).await.map_err(|e| {
        tracing::error!(error = ?e, "reading the restore hold failed");
        AdminError::internal()
    })
}

/// `GET /admin/volume-orphans`: the hold state and the orphan candidates (oldest first), read with the sweep's own predicate.
#[allow(clippy::result_large_err)]
pub async fn list_orphans_route(State(state): State<Arc<AdminState>>, _: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let hold = read_hold(&state).await?;
    let orphans = current_orphans(&state).await?;
    let names: Vec<String> = orphans.iter().map(|p| p.name.clone()).collect();
    let now = chrono::Utc::now();
    let items: Vec<_> = orphans
        .into_iter()
        .map(|p| {
            json!({
                "name": p.name,
                "volume_id": p.volume_id,
                "class": p.class,
                "size": p.size,
                "created_at": super::timefmt::rfc3339(p.created),
                "age_secs": (now - p.created).num_seconds().max(0),
            })
        })
        .collect();
    Ok(Json(json!({
        "held": hold.is_some(),
        "restored_at": super::timefmt::value(hold.as_ref().map(|h| h.restored_at)),
        "dump": hold.as_ref().and_then(|h| h.dump.clone()),
        "orphans": items,
        "names_sha256": names_sha256(&names),
    })))
}

/// The hex SHA-256 of the sorted orphan PVC names joined by `\n` (the optional second guard of a release: the reviewed SET, not just its size).
pub(crate) fn names_sha256<S: AsRef<str>>(names: &[S]) -> String {
    use sha2::Digest;
    let mut sorted: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
    sorted.sort_unstable();
    format!("{:x}", sha2::Sha256::digest(sorted.join("\n").as_bytes()))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseBody {
    expected_orphans: u64,
    /// Optional: the `names_sha256` of the list that was reviewed; when present it must equal the current one.
    #[serde(default)]
    expected_names_sha256: Option<String>,
}

/// `POST /admin/volume-orphans/release {"expected_orphans": N}`. Order: auth and grant, body, `409 no_hold`, `503 volumes_unavailable`,
/// the listing (`503`: never released blind), `409 orphans_changed` (the count, and the names hash when one was given), then the release
/// of the marker read at the start only (`409 hold_changed` when a newer restore marker replaced it meanwhile, `409 no_hold` when it was
/// released meanwhile), one audit row and the gauge.
#[allow(clippy::result_large_err)]
pub async fn release_orphans_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<ReleaseBody>,
) -> Result<Response, AdminError> {
    let no_hold = || AdminError::conflict("no_hold", "no restore hold is on");
    let marker = read_hold(&state).await?.ok_or_else(no_hold)?;
    let orphans = current_orphans(&state).await?;
    let current = orphans.len() as u64;
    let names: Vec<String> = orphans.iter().map(|p| p.name.clone()).collect();
    if current != body.expected_orphans {
        let message = format!("expected {} orphan PVC(s) but {current} are listed now; review and retry", body.expected_orphans);
        return Ok(AdminError::conflict("orphans_changed", message).into_response_with_current(current));
    }
    if let Some(expected) = &body.expected_names_sha256 {
        if !expected.eq_ignore_ascii_case(&names_sha256(&names)) {
            let message = format!("the {current} listed orphan PVC(s) are not the ones you reviewed (their names differ); review and retry");
            return Ok(AdminError::conflict("orphans_changed", message).into_response_with_current(current));
        }
    }
    match volume::release_restore_hold(&state.pool, principal, marker.id).await {
        Ok(true) => {}
        Ok(false) => {
            // The marker read above is no longer the newest unreleased one: say which.
            return Err(match read_hold(&state).await? {
                Some(_) => AdminError::conflict("hold_changed", "a newer restore marker replaced the hold you reviewed; list the orphans again"),
                None => no_hold(),
            });
        }
        Err(e) => {
            tracing::error!(error = ?e, "releasing the restore hold failed");
            return Err(AdminError::internal());
        }
    }
    crate::turn::volume::set_orphan_sweep_held(false);
    let reason = format!("restore hold released: expected_orphans={}", body.expected_orphans);
    if let Err(e) =
        kubeclaw_store::audit::insert_audit(&state.pool, principal.0, "admin", "volume-orphans:release", "allow", &reason, Some("admin")).await
    {
        tracing::error!(error = ?e, "writing the restore hold release audit row failed");
    }
    tracing::info!(admin = %principal.0, orphans = current, "restore hold released");
    Ok(Json(json!({ "released": true, "orphans": current })).into_response())
}

// ---------- instance routes ----------

#[derive(serde::Serialize)]
pub struct InstanceView {
    id: Uuid,
    class: String,
    scope: String,
    /// The user the instance belongs to, as a user reference.
    user: serde_json::Value,
    conversation_id: Option<Uuid>,
    pvc_name: String,
    size_mib: i32,
    /// `ready`, `busy` or `erasing`.
    status: String,
    stop_reason: Option<String>,
    /// The task a `task`-scoped instance belongs to.
    task_id: Option<Uuid>,
    /// The warm sandbox row whose pod holds the instance for its life.
    holder_warm_id: Option<Uuid>,
    #[serde(serialize_with = "super::timefmt::ser::dt")]
    created_at: chrono::DateTime<chrono::Utc>,
    #[serde(serialize_with = "super::timefmt::ser::dt")]
    last_used_at: chrono::DateTime<chrono::Utc>,
}

impl InstanceView {
    fn new(r: VolumeRow, users: &super::userref::UserRefs) -> Self {
        Self {
            id: r.id,
            class: r.class,
            scope: r.scope,
            user: users.get(r.principal),
            conversation_id: r.conversation_id,
            pvc_name: r.pvc_name,
            size_mib: r.size_mib,
            status: r.state,
            stop_reason: r.stop_reason,
            task_id: r.task_id,
            holder_warm_id: r.holder_warm_id,
            created_at: r.created_at,
            last_used_at: r.last_used_at,
        }
    }
}

async fn require_class(state: &AdminState, name: &str) -> Result<VolumeClass, AdminError> {
    volume::get_class(&state.pool, name)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(|| AdminError::not_found("no such volume class"))
}

pub async fn list_instances_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<InstanceView>>, AdminError> {
    let page = q.page().resolve()?;
    require_class(&state, &name).await?;
    let after = parse_ts_id(&page.after)?;
    let rows = volume::instances_page(&state.pool, &name, after, page.limit + 1)
        .await
        .map_err(|_| AdminError::internal())?;
    let users = super::userref::UserRefs::load(&state.pool, rows.iter().map(|r| r.principal).collect()).await?;
    let items: Vec<InstanceView> = rows.into_iter().map(|r| InstanceView::new(r, &users)).collect();
    Ok(Json(Page::from_probe(items, page.limit, |v| ts_id_key(v.created_at, v.id))))
}

/// A store erase that lost the race with a starting pod on every attempt is the retryable busy answer (`503` with `Retry-After`; the
/// repeat finds the holder and stops it); anything else is internal.
fn erase_error(e: anyhow::Error) -> AdminError {
    if e.downcast_ref::<volume::HolderRace>().is_none() {
        return AdminError::internal();
    }
    AdminError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "start_busy",
        "a sandbox was starting on the volume; try again",
    )
    .with_retry_after(2)
}

/// `DELETE /admin/volumes/:name/instances`: every live instance -> `erasing` (`operator`). The PVCs are deleted by the sweep.
pub async fn delete_instances_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    require_class(&state, &name).await?;
    let rows = volume::mark_class_erasing(&state.pool, &name, "operator")
        .await
        .map_err(erase_error)?;
    tracing::info!(admin = %principal.0, kind = "volume", name = %name, action = "delete_instances", marked = rows.len(), "admin volume instances erase");
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /admin/volumes/:name/instances/:id`: one instance -> `erasing` (`operator`); idempotent (an already erasing row is 204).
pub async fn delete_instance_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath((name, id)): AdminPath<(String, Uuid)>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let row = volume::get_instance(&state.pool, id)
        .await
        .map_err(|_| AdminError::internal())?;
    let Some(row) = row.filter(|r| r.class == name) else {
        // An instance that is gone (erased by the sweep) or never was: `204`, the repeat of a delete.
        return Ok(StatusCode::NO_CONTENT);
    };
    volume::mark_erasing(&state.pool, row.id, "operator")
        .await
        .map_err(erase_error)?;
    tracing::info!(admin = %principal.0, kind = "volume", name = %name, instance = %id, action = "delete_instance", "admin volume instance erase");
    Ok(StatusCode::NO_CONTENT)
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const CLASS: &[&str] = &["invalid_volume", "name_mismatch", "volume_immutable", "volumes_unavailable"];
    const ORPHANS: &[&str] = &["volumes_unavailable", "kubernetes_unavailable"];
    let class_body = obj_opt(
        vec![("name", string()), ("scope", enum_of(&kubeclaw_store::volume::SCOPES))],
        vec![
            ("size_mib", integer()),
            ("storage_class", string()),
            ("idle_days", integer()),
            ("claim", string()),
            ("description", string()),
            ("retain_seconds", integer()),
        ],
    );
    let release = obj_opt(vec![("expected_orphans", integer())], vec![("expected_names_sha256", string())]);
    vec![
        doc("GET", "/admin/volumes", "List volume classes, ordered by name.", "volumes").paged().ok(200, page(r("VolumeClass"))),
        doc("GET", "/admin/volume-orphans", "The post-restore hold on orphan PVC deletion and the orphan candidates (a report).", "volumes")
            .ok(200, r("VolumeOrphans"))
            .errors(ORPHANS),
        doc("POST", "/admin/volume-orphans/release", "Release the restore hold after the operator reviewed the orphans (a report).", "volumes")
            .body(release)
            .ok(200, r("VolumeOrphansReleased"))
            .errors(&["no_hold", "orphans_changed", "hold_changed", "volumes_unavailable", "kubernetes_unavailable"]),
        doc("PUT", "/admin/volumes/:name", "Create or replace a volume class (201 created, 200 replaced).", "volumes")
            .body(class_body)
            .ok(201, r("VolumeClass"))
            .ok(200, r("VolumeClass"))
            .errors(CLASS),
        doc("GET", "/admin/volumes/:name", "One volume class.", "volumes").ok(200, r("VolumeClass")),
        doc("DELETE", "/admin/volumes/:name", "Delete a volume class (repeatable).", "volumes")
            .no_content(204)
            .errors(&["volume_in_use", "volume_has_instances"]),
        doc("GET", "/admin/volumes/:name/instances", "List the instances of a class.", "volumes").paged().ok(200, page(r("VolumeInstance"))),
        doc("DELETE", "/admin/volumes/:name/instances", "Mark every live instance of the class erasing (204; the coordinator deletes the PVCs).", "volumes").no_content(204).errors(&["start_busy"]),
        doc("DELETE", "/admin/volumes/:name/instances/:id", "Mark one instance erasing.", "volumes").no_content(204).errors(&["start_busy"]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_holder_race_is_a_retryable_503_and_other_errors_stay_internal() {
        let busy = erase_error(volume::HolderRace.into());
        assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(busy.code, "start_busy");
        assert_eq!(busy.retry_after_secs, Some(2));
        let other = erase_error(anyhow::anyhow!("boom"));
        assert_eq!(other.status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    fn d(class: &str, path: &str) -> VolumeDecl {
        VolumeDecl {
            class: class.into(),
            path: path.into(),
            read_only: None,
        }
    }

    #[test]
    fn paths() {
        for ok in [
            "/data",
            "/mnt/cache",
            "/var/lib/x",
            "/workspacex",
            "/tmpx",
            "/devx",
        ] {
            assert!(check_decls(&[d("c", ok)], false).is_ok(), "{ok}");
        }
        for bad in [
            "/",
            "data",
            "/data/",
            "/a//b",
            "/a/./b",
            "/a/../b",
            "/tmp",
            "/tmp/x",
            "/dev/shm",
            "/dev/shm/x",
            "/.kubeclaw",
            "/.kubeclaw/exec",
            "/var/run/kubeclaw",
            "/var/run/kubeclaw/token",
            "/run/kubeclaw/x",
            "/workspace",
            "/workspace/turn-1",
            "/work",
            "/work/x",
            "/proc",
            "/sys/x",
            "/a b",
            "/a\tb",
        ] {
            assert!(check_decls(&[d("c", bad)], false).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_path_may_not_be_a_parent_of_a_reserved_one_nor_longer_than_255_bytes() {
        assert!(check_decls(&[d("c", "/var/lib")], false).is_ok(), "a sibling of /var/run is fine");
        assert!(check_decls(&[d("c", "/runtime")], false).is_ok(), "prefix text alone is not a parent");
        assert!(check_decls(&[d("c", &format!("/{}", "a".repeat(254)))], false).is_ok(), "255 bytes");
        assert!(check_decls(&[d("c", &format!("/{}", "a".repeat(255)))], false).is_err(), "256 bytes");
    }

    #[test]
    fn sandbox_may_use_work_exactly() {
        assert!(check_decls(&[d("c", "/work")], true).is_ok());
        assert!(check_decls(&[d("c", "/work/x")], true).is_err());
        assert!(check_decls(&[d("c", "/work")], false).is_err());
    }

    #[test]
    fn distinct_and_bounded() {
        assert!(
            check_decls(&[d("a", "/x"), d("a", "/y")], false).is_err(),
            "class twice"
        );
        assert!(
            check_decls(&[d("a", "/x"), d("b", "/x")], false).is_err(),
            "path twice"
        );
        let five: Vec<VolumeDecl> = (0..5)
            .map(|i| d(&format!("c{i}"), &format!("/p{i}")))
            .collect();
        assert!(check_decls(&five, false).is_err());
        assert!(check_decls(&five[..4], false).is_ok());
        assert!(check_decls(&[d("Bad", "/x")], false).is_err());
    }

    fn class(name: &str, scope: &str) -> VolumeClass {
        VolumeClass {
            name: name.into(),
            scope: scope.into(),
            size_mib: (scope != "deployment").then_some(64),
            storage_class: None,
            idle_days: (scope != "deployment").then_some(30),
            claim: (scope == "deployment").then(|| "shared".to_string()),
            description: String::new(),
            retain_seconds: 0,
        }
    }

    #[test]
    fn resolve_forces_deployment_read_only_and_refuses_unknown() {
        let classes = [class("dep", "deployment"), class("mine", "principal")];
        let out = resolve_decls(&[d("dep", "/ref"), d("mine", "/data")], &classes, false).unwrap();
        assert_eq!(out[0].read_only, Some(true));
        assert_eq!(out[1].read_only, None);
        let mut rw = d("dep", "/ref");
        rw.read_only = Some(false);
        assert!(resolve_decls(&[rw], &classes, false).is_err());
        assert!(resolve_decls(&[d("nope", "/x")], &classes, false).is_err());
    }

    #[test]
    fn parallel_safe_refuses_only_writable_volumes() {
        let classes = [class("dep", "deployment"), class("mine", "principal")];
        assert!(
            resolve_decls(&[d("dep", "/ref")], &classes, true).is_ok(),
            "a deployment class is read-only"
        );
        assert!(resolve_decls(&[d("mine", "/data")], &classes, true).is_err());
        let mut ro = d("mine", "/data");
        ro.read_only = Some(true);
        assert!(resolve_decls(&[ro], &classes, true).is_ok());
    }

    #[test]
    fn class_validation() {
        let ok = |v: serde_json::Value| validate_class(&v, 10240);
        let c = ok(json!({"name": "scratch", "scope": "principal", "size_mib": 512})).unwrap();
        assert_eq!(c.idle_days, Some(30), "default");
        assert!(ok(json!({"name": "scratch", "scope": "conversation", "size_mib": 64, "idle_days": 365, "storage_class": "fast"})).is_ok());
        assert!(ok(json!({"name": "ref", "scope": "deployment", "claim": "shared-data"})).is_ok());
        let t = ok(json!({"name": "tmp", "scope": "task", "size_mib": 64, "retain_seconds": 86400})).unwrap();
        assert_eq!((t.idle_days, t.retain_seconds), (None, 86400), "a task class has no idle_days default");
        assert_eq!(ok(json!({"name": "tmp", "scope": "task", "size_mib": 64})).unwrap().retain_seconds, 0);
        for bad in [
            json!({"name": "t", "scope": "task", "size_mib": 64, "idle_days": 3}),
            json!({"name": "t", "scope": "task", "size_mib": 64, "claim": "x"}),
            json!({"name": "t", "scope": "task", "size_mib": 64, "retain_seconds": 86401}),
            json!({"name": "t", "scope": "principal", "size_mib": 64, "retain_seconds": 1}),
            json!({"name": "t", "scope": "deployment", "claim": "x", "retain_seconds": 1}),
        ] {
            assert!(ok(bad.clone()).is_err(), "{bad}");
        }
        for bad in [
            json!({"name": "Scratch", "scope": "principal", "size_mib": 512}),
            json!({"name": "s", "scope": "tool", "size_mib": 512}),
            json!({"name": "s", "scope": "principal"}),
            json!({"name": "s", "scope": "principal", "size_mib": 63}),
            json!({"name": "s", "scope": "principal", "size_mib": 10241}),
            json!({"name": "s", "scope": "principal", "size_mib": 512, "idle_days": 0}),
            json!({"name": "s", "scope": "principal", "size_mib": 512, "idle_days": 366}),
            json!({"name": "s", "scope": "principal", "size_mib": 512, "claim": "x"}),
            json!({"name": "s", "scope": "deployment"}),
            json!({"name": "s", "scope": "deployment", "claim": "kc-vol-abc"}),
            json!({"name": "s", "scope": "deployment", "claim": "x", "size_mib": 512}),
            json!({"name": "s", "scope": "deployment", "claim": "x", "storage_class": "fast"}),
            json!({"name": "s", "scope": "deployment", "claim": "x", "idle_days": 3}),
            json!({"name": "s", "scope": "principal", "size_mib": 512, "bogus": 1}),
        ] {
            assert!(ok(bad.clone()).is_err(), "{bad}");
        }
    }
}
