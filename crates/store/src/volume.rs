//! `volume_class` and `managed_volume` (docs/specs/2026-11-26-v2-managed-volumes.md V1-V10, V14): operator-registered volume classes and
//! the per-principal / per-conversation PVC instances the coordinator provisions for them.
//!
//! Instances follow the `warm_sandbox` pattern: every transition is ONE conditional statement (or one short transaction), no database
//! lock is held while a call runs, and the store never talks to Kubernetes: callers delete the PVCs whose names the erase and sweep
//! functions return. The one difference to warm sandboxes: a row created by `create_instance` is born `busy` and owned by the creator
//! (so no other call mounts the PVC before it exists); the creator then releases it like any other holder.
//!
//! Lock order (no cycles): `"user"` FOR SHARE, `conversation` FOR SHARE, `task` FOR SHARE (task classes), `volume_class` row (FOR SHARE here, FOR UPDATE in class
//! put/delete), then the cap advisory lock.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use std::time::Duration;
use uuid::Uuid;

/// The partial unique index behind `CreateError::Exists`.
const LIVE_INDEX: &str = "managed_volume_live_idx";

/// The transaction advisory lock key serialising the cap check and the insert of `create_instance`.
const CAP_LOCK_KEY: &str = "managed_volume:caps";

pub const SCOPES: [&str; 4] = ["deployment", "principal", "conversation", "task"];

/// The PVC name of a volume row: `kc-vol-` and the first 12 hex digits of its id (V6). The sweep's orphan guard matches this shape.
pub fn pvc_name(id: Uuid) -> String {
    format!("kc-vol-{}", &id.simple().to_string()[..12])
}

fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

// ---------- declarations (manifest `volumes`) ----------

/// One entry of a tool's or sandbox's `volumes` array (V4). `read_only` absent = writable for a principal or conversation class; a
/// deployment class is always mounted read-only (the admin route stores `Some(true)` for it).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VolumeDecl {
    pub class: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
}

/// The distinct class names of a declaration list, in order of first mention.
pub fn declared_classes(decls: &[VolumeDecl]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in decls {
        if !out.contains(&d.class) {
            out.push(d.class.clone());
        }
    }
    out
}

/// The class names of a stored `volumes` value (a pre-image): anything unreadable names none.
pub fn classes_of_json(v: Option<&serde_json::Value>) -> Vec<String> {
    v.and_then(|v| serde_json::from_value::<Vec<VolumeDecl>>(v.clone()).ok())
        .map(|d| declared_classes(&d))
        .unwrap_or_default()
}

/// The stored form: NULL for none.
pub fn decls_to_json(decls: &[VolumeDecl]) -> anyhow::Result<Option<serde_json::Value>> {
    if decls.is_empty() {
        Ok(None)
    } else {
        Ok(Some(serde_json::to_value(decls)?))
    }
}

/// The folded `volumes` column. A value that does not parse (a hand edit) is loud and reads as none: the tool then mounts nothing
/// rather than guessing, and the turn layer refuses nothing it cannot see; a hand-edited row is the operator's to fix.
pub fn decls_from_db(kind: &str, name: &str, v: Option<serde_json::Value>) -> Vec<VolumeDecl> {
    let Some(v) = v else { return Vec::new() };
    match serde_json::from_value::<Vec<VolumeDecl>>(v.clone()) {
        Ok(d) => d,
        Err(_) => {
            tracing::warn!(kind = ?kind, name = ?name, value = %v, "a manifest row carries an unreadable volumes value; ignoring it");
            Vec::new()
        }
    }
}

#[derive(Debug)]
pub enum LockError {
    Unknown(String),
    Db(anyhow::Error),
}

/// Locks the named classes FOR SHARE inside the caller's transaction (in name order) and returns `(name, scope)` for each; the first that
/// does not exist is `LockError::Unknown`.
pub async fn lock_classes_shared(tx: &mut PgConnection, classes: &[String]) -> Result<Vec<(String, String)>, LockError> {
    let mut sorted: Vec<&String> = classes.iter().collect();
    sorted.sort();
    let mut out = Vec::with_capacity(sorted.len());
    for c in sorted {
        let found: Option<String> = sqlx::query_scalar("SELECT scope FROM volume_class WHERE name = $1 FOR SHARE")
            .bind(c)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| LockError::Db(e.into()))?;
        match found {
            Some(scope) => out.push((c.clone(), scope)),
            None => return Err(LockError::Unknown(c.clone())),
        }
    }
    Ok(out)
}

/// The classes of `new` that need `admin:volumes` against the stored `old` list: every class whose entry is not already stored with the
/// same path and no looser `read_only` (a new class, a changed path, or `read_only` flipped to writable). Removing entries needs nothing.
pub fn widened_classes(old: &[VolumeDecl], new: &[VolumeDecl]) -> Vec<String> {
    let ro = |d: &VolumeDecl| d.read_only == Some(true);
    let mut out: Vec<String> = Vec::new();
    for n in new {
        let same_or_tighter = old.iter().any(|o| o.class == n.class && o.path == n.path && (ro(n) || !ro(o)));
        if !same_or_tighter && !out.contains(&n.class) {
            out.push(n.class.clone());
        }
    }
    out
}

/// The parsed pre-image of a stored `volumes` value; unreadable reads as none (so everything counts as widened).
pub fn old_decls(v: Option<&serde_json::Value>) -> Vec<VolumeDecl> {
    v.and_then(|v| serde_json::from_value::<Vec<VolumeDecl>>(v.clone()).ok()).unwrap_or_default()
}

// ---------- classes ----------

/// A registered volume class (V3). A `deployment` class has `claim` and nothing else; the other scopes have `size_mib` and `idle_days`
/// (and optionally `storage_class`). The admin route validates and defaults; the table CHECKs keep the shape.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VolumeClass {
    pub name: String,
    /// `deployment`, `principal` or `conversation`.
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_mib: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<String>,
    #[serde(default)]
    pub description: String,
    /// Task classes only: seconds the volume is kept after its task ended (0 = erased at the next sweep).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retain_seconds: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(sqlx::FromRow)]
struct ClassRow {
    name: String,
    scope: String,
    size_mib: Option<i32>,
    storage_class: Option<String>,
    idle_days: Option<i32>,
    claim: Option<String>,
    description: String,
    retain_seconds: i32,
}

const CLASS_COLUMNS: &str =
    "name, scope, size_mib, storage_class, idle_days, claim, description, retain_seconds";

fn class_from_row(r: ClassRow) -> VolumeClass {
    VolumeClass {
        name: r.name,
        scope: r.scope,
        size_mib: r.size_mib.and_then(|n| u32::try_from(n).ok()),
        storage_class: r.storage_class,
        idle_days: r.idle_days.and_then(|n| u32::try_from(n).ok()),
        claim: r.claim,
        description: r.description,
        retain_seconds: u32::try_from(r.retain_seconds).unwrap_or(0),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassPutOutcome {
    Created,
    Updated,
}

#[derive(Debug)]
pub enum ClassPutError {
    /// `size_mib`, `storage_class` or `scope` changed while the class has instances (409).
    Immutable {
        field: &'static str,
        instances: i64,
    },
    Db(anyhow::Error),
}

impl std::fmt::Display for ClassPutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClassPutError::Immutable { field, instances } => {
                write!(
                    f,
                    "{field} cannot change while the class has {instances} instance(s)"
                )
            }
            ClassPutError::Db(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for ClassPutError {}

impl From<sqlx::Error> for ClassPutError {
    fn from(e: sqlx::Error) -> Self {
        ClassPutError::Db(e.into())
    }
}

/// Upsert by name. Under a row lock on the class (so a concurrent `create_instance`, which holds the class FOR SHARE, serialises with it),
/// `scope`, `size_mib` and `storage_class` are refused while any instance row exists (erasing rows included: their PVCs still exist).
pub async fn put_class(pool: &PgPool, c: &VolumeClass) -> Result<ClassPutOutcome, ClassPutError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("volume_class:{}", c.name))
        .execute(&mut *tx)
        .await?;
    let existing: Option<ClassRow> = sqlx::query_as(&format!(
        "SELECT {CLASS_COLUMNS} FROM volume_class WHERE name = $1 FOR UPDATE"
    ))
    .bind(&c.name)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(old) = existing.map(class_from_row) {
        let field = if old.scope != c.scope {
            Some("scope")
        } else if old.size_mib != c.size_mib {
            Some("size_mib")
        } else if old.storage_class != c.storage_class {
            Some("storage_class")
        } else {
            None
        };
        if let Some(field) = field {
            let instances: i64 =
                sqlx::query_scalar("SELECT count(*) FROM managed_volume WHERE class = $1")
                    .bind(&c.name)
                    .fetch_one(&mut *tx)
                    .await?;
            if instances > 0 {
                return Err(ClassPutError::Immutable { field, instances });
            }
        }
    }
    let created: bool = sqlx::query_scalar(
        "INSERT INTO volume_class (name, scope, size_mib, storage_class, idle_days, claim, description, retain_seconds) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
         ON CONFLICT (name) DO UPDATE SET scope = EXCLUDED.scope, size_mib = EXCLUDED.size_mib, storage_class = EXCLUDED.storage_class, \
            idle_days = EXCLUDED.idle_days, claim = EXCLUDED.claim, description = EXCLUDED.description, \
            retain_seconds = EXCLUDED.retain_seconds, updated_at = now() \
         RETURNING (xmax = 0)",
    )
    .bind(&c.name)
    .bind(&c.scope)
    .bind(c.size_mib.map(i32::try_from).transpose().map_err(|e| ClassPutError::Db(e.into()))?)
    .bind(&c.storage_class)
    .bind(c.idle_days.map(i32::try_from).transpose().map_err(|e| ClassPutError::Db(e.into()))?)
    .bind(&c.claim)
    .bind(&c.description)
    .bind(i32::try_from(c.retain_seconds).map_err(|e| ClassPutError::Db(e.into()))?)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(if created {
        ClassPutOutcome::Created
    } else {
        ClassPutOutcome::Updated
    })
}

pub async fn get_class(pool: &PgPool, name: &str) -> anyhow::Result<Option<VolumeClass>> {
    let row: Option<ClassRow> = sqlx::query_as(&format!(
        "SELECT {CLASS_COLUMNS} FROM volume_class WHERE name = $1"
    ))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(class_from_row))
}

/// Every class, ordered by name.
pub async fn list_classes(pool: &PgPool) -> anyhow::Result<Vec<VolumeClass>> {
    let rows: Vec<ClassRow> = sqlx::query_as(&format!(
        "SELECT {CLASS_COLUMNS} FROM volume_class ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(class_from_row).collect())
}

/// The registered classes among `names` (the manifest validators' existence check, one query).
pub async fn classes_named(pool: &PgPool, names: &[String]) -> anyhow::Result<Vec<VolumeClass>> {
    let rows: Vec<ClassRow> = sqlx::query_as(&format!(
        "SELECT {CLASS_COLUMNS} FROM volume_class WHERE name = ANY($1) ORDER BY name"
    ))
    .bind(names)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(class_from_row).collect())
}

/// The names of the task-scoped classes (the listing needs them to hide a class whose volumes the context cannot use).
pub async fn task_class_names(pool: &PgPool) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT name FROM volume_class WHERE scope = 'task' ORDER BY name")
        .fetch_all(pool)
        .await?)
}

/// Whether `task` exists and is running: the check a per-call acquire of an existing task volume makes before it takes the row.
pub async fn task_running(pool: &PgPool, task: Uuid) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar::<_, i32>("SELECT 1 FROM task WHERE id = $1 AND status = 'running'")
        .bind(task)
        .fetch_optional(pool)
        .await?
        .is_some())
}

/// Every deployment class's `claim`: the orphan sweep must never touch them (V11).
pub async fn class_claims(pool: &PgPool) -> anyhow::Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT claim FROM volume_class WHERE claim IS NOT NULL ORDER BY claim")
            .fetch_all(pool)
            .await?,
    )
}

#[derive(Debug)]
pub enum ClassDeleteError {
    /// Tool or sandbox manifests name the class (`tool:<name>` / `sandbox:<name>`): delete 409.
    Referenced(Vec<String>),
    /// The class has this many instance rows (erasing ones included): delete 409.
    HasInstances(i64),
    Db(anyhow::Error),
}

impl std::fmt::Display for ClassDeleteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClassDeleteError::Referenced(by) => {
                write!(f, "the class is named by {}", by.join(", "))
            }
            ClassDeleteError::HasInstances(n) => write!(f, "the class has {n} instance(s)"),
            ClassDeleteError::Db(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for ClassDeleteError {}

impl From<sqlx::Error> for ClassDeleteError {
    fn from(e: sqlx::Error) -> Self {
        ClassDeleteError::Db(e.into())
    }
}

/// Deletes a class. `Ok(false)` = no such class. Refused while a manifest names it or an instance row exists. The class row is locked
/// FOR UPDATE first; manifest writers that name a class lock it FOR SHARE (`registry::put_tool_guarded`, `sandbox::put_guarded`), so a
/// manifest cannot slip in between the reference check and the delete.
pub async fn delete_class(pool: &PgPool, name: &str) -> Result<bool, ClassDeleteError> {
    let mut tx = pool.begin().await?;
    let found: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM volume_class WHERE name = $1 FOR UPDATE")
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?;
    if found.is_none() {
        return Ok(false);
    }
    let mut by: Vec<String> = sqlx::query_scalar(
        "SELECT 'tool:' || t.name FROM tool_manifest t WHERE t.volumes IS NOT NULL AND EXISTS \
            (SELECT 1 FROM jsonb_array_elements(CASE WHEN jsonb_typeof(t.volumes) = 'array' THEN t.volumes ELSE '[]'::jsonb END) v WHERE v->>'class' = $1) \
         UNION ALL \
         SELECT 'sandbox:' || s.name FROM sandbox_manifest s WHERE s.volumes IS NOT NULL AND EXISTS \
            (SELECT 1 FROM jsonb_array_elements(CASE WHEN jsonb_typeof(s.volumes) = 'array' THEN s.volumes ELSE '[]'::jsonb END) v WHERE v->>'class' = $1) \
         ORDER BY 1",
    )
    .bind(name)
    .fetch_all(&mut *tx)
    .await?;
    if !by.is_empty() {
        by.sort();
        return Err(ClassDeleteError::Referenced(by));
    }
    let instances: i64 = sqlx::query_scalar("SELECT count(*) FROM managed_volume WHERE class = $1")
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;
    if instances > 0 {
        return Err(ClassDeleteError::HasInstances(instances));
    }
    sqlx::query("DELETE FROM volume_class WHERE name = $1")
        .bind(name)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

// ---------- instances ----------

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct VolumeRow {
    pub id: Uuid,
    pub class: String,
    /// `principal`, `conversation` or `task`.
    pub scope: String,
    pub principal: Uuid,
    pub conversation_id: Option<Uuid>,
    pub pvc_name: String,
    pub size_mib: i32,
    /// `ready`, `busy` or `erasing`.
    pub state: String,
    pub owner_instance: Option<Uuid>,
    pub lease_until: Option<DateTime<Utc>>,
    /// Set by [`mark_provisioned`] once the creator has confirmed the PVC exists; NULL = the PVC may not exist.
    pub provisioned_at: Option<DateTime<Utc>>,
    pub stop_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: DateTime<Utc>,
    /// Set for a task-scoped row (always with a conversation).
    pub task_id: Option<Uuid>,
    /// The `warm_sandbox` row of the pod that holds the volume for its life (no lease, no heartbeat).
    pub holder_warm_id: Option<Uuid>,
}

const COLUMNS: &str = "id, class, scope, principal, conversation_id, pvc_name, size_mib, state, owner_instance, lease_until, provisioned_at, \
    stop_reason, created_at, last_used_at, task_id, holder_warm_id";

/// `COLUMNS` qualified with the alias `m` (for UPDATE ... FROM).
const COLUMNS_M: &str = "m.id, m.class, m.scope, m.principal, m.conversation_id, m.pvc_name, m.size_mib, m.state, m.owner_instance, \
    m.lease_until, m.provisioned_at, m.stop_reason, m.created_at, m.last_used_at, m.task_id, m.holder_warm_id";

/// The operator caps (`KUBECLAW_VOLUME_PER_PRINCIPAL`, `KUBECLAW_VOLUME_PRINCIPAL_MAX_MIB`, `KUBECLAW_VOLUME_TOTAL`). All count every row,
/// `erasing` included (the PVC still exists).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    pub per_principal: u32,
    pub principal_mib: u64,
    pub total: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapKind {
    PerPrincipal,
    PrincipalMib,
    Total,
}

impl CapKind {
    /// The reason text of `your storage quota is full: <reason>` (V8).
    pub fn reason(self) -> &'static str {
        match self {
            CapKind::PerPrincipal => "too many volumes",
            CapKind::PrincipalMib => "total size limit reached",
            CapKind::Total => "the deployment's volume limit is reached",
        }
    }
}

#[derive(Debug)]
pub enum CreateError {
    CapExceeded(CapKind),
    /// A non-erasing row already exists for the scope key (a concurrent create won, or the caller did not look first).
    Exists,
    /// The conversation was erased or the principal is disabled or erased: no row is created.
    Gone,
    /// The task of a task-scoped class is not running (ended, cancelled or deleted): no row is created.
    TaskEnded,
    /// No such class.
    UnknownClass,
    /// The class is a deployment class, or its scope does not match the key given (a conversation id for a principal class and so on).
    BadScope,
    /// A deadlock or serialization failure: retryable.
    Busy,
    Db(anyhow::Error),
}

impl std::fmt::Display for CreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CreateError::CapExceeded(k) => write!(f, "{}", k.reason()),
            CreateError::Exists => write!(f, "a volume already exists for this scope"),
            CreateError::Gone => write!(f, "the conversation or the principal is gone"),
            CreateError::TaskEnded => write!(f, "the task has ended"),
            CreateError::UnknownClass => write!(f, "no such volume class"),
            CreateError::BadScope => write!(
                f,
                "the class is not a managed (principal, conversation or task) class for this key"
            ),
            CreateError::Busy => write!(f, "the database was busy"),
            CreateError::Db(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for CreateError {}

impl From<sqlx::Error> for CreateError {
    fn from(e: sqlx::Error) -> Self {
        let live_idx = e.as_database_error().is_some_and(|d| {
            d.code().as_deref() == Some("23505") && d.constraint() == Some(LIVE_INDEX)
        });
        if live_idx {
            CreateError::Exists
        } else if crate::db::is_retryable_sqlx(&e) {
            CreateError::Busy
        } else {
            CreateError::Db(e.into())
        }
    }
}

/// Cap check and the insert, in ONE transaction under a transaction advisory lock: two concurrent creates cannot both pass a cap. The
/// row copies `scope` and `size_mib` from the class (read FOR SHARE, so a class edit cannot interleave) and is created `busy`, owned
/// by `owner` with a lease of `lease`; `pvc_name` is [`pvc_name`] of `id`. The user (active) and, for a conversation-scoped class, the
/// conversation are locked FOR SHARE first: an erase committed before the lock yields `Gone`, one after it marks this row `erasing`.
///
/// The caller MUST pass the turn's own principal and, for a conversation-scoped class, the conversation of that same turn: the store cannot
/// check that the pair belongs together (it only checks both exist), so a mismatched pair would create a row under the wrong owner.
/// The row is `busy` and UNPROVISIONED: the creator creates the PVC, then calls [`mark_provisioned`] (or [`abandon`] on failure); only then can
/// [`release`] return it to `ready`.
pub async fn create_instance(
    pool: &PgPool,
    id: Uuid,
    class: &str,
    principal: Uuid,
    conversation_id: Option<Uuid>,
    task_id: Option<Uuid>,
    caps: Caps,
    owner: Uuid,
    lease: Duration,
) -> Result<VolumeRow, CreateError> {
    let mut tx = pool.begin().await?;
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM \"user\" WHERE id = $1 FOR SHARE")
            .bind(principal)
            .fetch_optional(&mut *tx)
            .await?;
    if status.as_deref() != Some("active") {
        return Err(CreateError::Gone);
    }
    if let Some(conv) = conversation_id {
        let found: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM conversation WHERE id = $1 FOR SHARE")
                .bind(conv)
                .fetch_optional(&mut *tx)
                .await?;
        if found.is_none() {
            return Err(CreateError::Gone);
        }
    }
    // A task key without a conversation fits no class (`key_fits` below refuses it as `BadScope`), so only a full key is checked here.
    if let (Some(task), Some(conv)) = (task_id, conversation_id) {
        // The task must also belong to this principal and conversation: a foreign task id is refused exactly as an ended one.
        let running: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM task WHERE id = $1 AND status = 'running' AND principal = $2 AND conversation_id = $3 FOR SHARE",
        )
        .bind(task)
        .bind(principal)
        .bind(conv)
        .fetch_optional(&mut *tx)
        .await?;
        if running.is_none() {
            return Err(CreateError::TaskEnded);
        }
    }
    let cls: Option<(String, Option<i32>)> =
        sqlx::query_as("SELECT scope, size_mib FROM volume_class WHERE name = $1 FOR SHARE")
            .bind(class)
            .fetch_optional(&mut *tx)
            .await?;
    let (scope, size_mib) = match cls {
        None => return Err(CreateError::UnknownClass),
        Some((scope, Some(size_mib))) => (scope, size_mib),
        Some((_, None)) => return Err(CreateError::BadScope),
    };
    if !key_fits(&scope, conversation_id, task_id) {
        return Err(CreateError::BadScope);
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(CAP_LOCK_KEY)
        .execute(&mut *tx)
        .await?;
    let (mine, mine_mib, total): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE principal = $1), COALESCE(sum(size_mib) FILTER (WHERE principal = $1), 0)::bigint, count(*) \
         FROM managed_volume",
    )
    .bind(principal)
    .fetch_one(&mut *tx)
    .await?;
    if mine >= i64::from(caps.per_principal) {
        return Err(CreateError::CapExceeded(CapKind::PerPrincipal));
    }
    if u64::try_from(mine_mib)
        .unwrap_or(u64::MAX)
        .saturating_add(u64::try_from(size_mib).unwrap_or(0))
        > caps.principal_mib
    {
        return Err(CreateError::CapExceeded(CapKind::PrincipalMib));
    }
    if total >= i64::from(caps.total) {
        return Err(CreateError::CapExceeded(CapKind::Total));
    }
    let row: VolumeRow = sqlx::query_as(&format!(
        "INSERT INTO managed_volume (id, class, scope, principal, conversation_id, task_id, pvc_name, size_mib, state, owner_instance, lease_until) \
         VALUES ($1, $2, $3, $4, $5, $10, $6, $7, 'busy', $8, now() + make_interval(secs => $9)) RETURNING {COLUMNS}"
    ))
    .bind(id)
    .bind(class)
    .bind(&scope)
    .bind(principal)
    .bind(conversation_id)
    .bind(pvc_name(id))
    .bind(size_mib)
    .bind(owner)
    .bind(secs(lease))
    .bind(task_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row)
}

/// The key shape each scope needs: a principal row has neither conversation nor task, a conversation row a conversation, a task row both.
fn key_fits(scope: &str, conversation_id: Option<Uuid>, task_id: Option<Uuid>) -> bool {
    match scope {
        "principal" => conversation_id.is_none() && task_id.is_none(),
        "conversation" => conversation_id.is_some() && task_id.is_none(),
        "task" => conversation_id.is_some() && task_id.is_some(),
        _ => false,
    }
}

/// The scope key's non-erasing row, if any (non-locking).
pub async fn get_instance_for(
    pool: &PgPool,
    class: &str,
    principal: Uuid,
    conversation_id: Option<Uuid>,
    task_id: Option<Uuid>,
) -> anyhow::Result<Option<VolumeRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM managed_volume WHERE class = $1 AND principal = $2 AND conversation_id IS NOT DISTINCT FROM $3 \
            AND task_id IS NOT DISTINCT FROM $4 AND state <> 'erasing'"
    ))
    .bind(class)
    .bind(principal)
    .bind(conversation_id)
    .bind(task_id)
    .fetch_optional(pool)
    .await?)
}

/// One row by id, any state (also the busy poll).
pub async fn get_instance(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<VolumeRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM managed_volume WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

/// The outcome of [`acquire`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Acquire {
    /// The row was `ready` and is now `busy`, owned by the caller (the returned row is the updated one).
    Acquired(VolumeRow),
    /// Another call holds it (or its lapsed lease awaits the sweep): poll again.
    Busy,
    /// The row is `erasing`: never mounted again; the caller looks up (or creates) the scope's live row.
    Erasing,
    /// No such row.
    None,
}

/// Short transaction: lock the row, then `ready` -> `busy` with owner, lease and `last_used_at`. No lock outlives the call; a busy row
/// is reported, never waited for.
pub async fn acquire(
    pool: &PgPool,
    id: Uuid,
    owner: Uuid,
    lease: Duration,
) -> anyhow::Result<Acquire> {
    let mut tx = pool.begin().await?;
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM managed_volume WHERE id = $1 FOR NO KEY UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    match state.as_deref() {
        None => return Ok(Acquire::None),
        Some("busy") => return Ok(Acquire::Busy),
        Some("erasing") => return Ok(Acquire::Erasing),
        Some(_) => {}
    }
    let row: VolumeRow = sqlx::query_as(&format!(
        "UPDATE managed_volume SET state = 'busy', owner_instance = $2, lease_until = now() + make_interval(secs => $3), last_used_at = now() \
         WHERE id = $1 RETURNING {COLUMNS}"
    ))
    .bind(id)
    .bind(owner)
    .bind(secs(lease))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Acquire::Acquired(row))
}

/// Converts the per-call lease `owner` holds on a provisioned `busy` volume into a hold of the warm row `warm_id`: the lease, owner and
/// heartbeat are gone, only `holder_warm_id` keeps the volume `busy`. False = the lease lapsed, the volume is unprovisioned, already
/// held, or owned by someone else (nothing changes).
pub(crate) async fn convert_to_hold(
    tx: &mut PgConnection,
    volume_id: Uuid,
    warm_id: Uuid,
    owner: Uuid,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE managed_volume SET holder_warm_id = $2, owner_instance = NULL, lease_until = NULL \
         WHERE id = $1 AND owner_instance = $3 AND lease_until > now() AND provisioned_at IS NOT NULL AND state = 'busy' \
            AND holder_warm_id IS NULL",
    )
    .bind(volume_id)
    .bind(warm_id)
    .bind(owner)
    .execute(&mut *tx)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// The volumes of a starting pod: lock them `FOR UPDATE` in ascending id (the caller already inserted the warm row), then convert each
/// lease into a hold. The first volume that does not convert is the error; the caller rolls back.
pub(crate) async fn hold_all(
    tx: &mut PgConnection,
    volumes: &[Uuid],
    warm_id: Uuid,
    owner: Uuid,
) -> Result<(), crate::warm_sandbox::StartError> {
    let mut ids = volumes.to_vec();
    ids.sort();
    ids.dedup();
    for id in ids {
        sqlx::query("SELECT 1 FROM managed_volume WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        let converted = convert_to_hold(tx, id, warm_id, owner)
            .await
            .map_err(|e| match e.downcast::<sqlx::Error>() {
                Ok(db) => crate::warm_sandbox::StartError::from(db),
                Err(other) => crate::warm_sandbox::StartError::Db(other),
            })?;
        if !converted {
            return Err(crate::warm_sandbox::StartError::VolumeBusy(id));
        }
    }
    Ok(())
}

/// Releases every hold of the warm row `warm_id`; call it in the transaction that deleted the row, AFTER the warm `DELETE`. A `busy`
/// volume becomes `ready` (`last_used_at` advances); an `erasing` one stays `erasing`. Returns how many volumes were released.
pub async fn release_holds_of(tx: &mut PgConnection, warm_id: Uuid) -> anyhow::Result<u64> {
    // Lock the held rows in ascending id first (the multi-volume lock rule), then update.
    sqlx::query("SELECT id FROM managed_volume WHERE holder_warm_id = $1 ORDER BY id FOR UPDATE")
        .bind(warm_id)
        .fetch_all(&mut *tx)
        .await?;
    let res = sqlx::query(
        "UPDATE managed_volume SET holder_warm_id = NULL, owner_instance = NULL, lease_until = NULL, \
            state = CASE WHEN state = 'busy' THEN 'ready' ELSE state END, \
            last_used_at = CASE WHEN state = 'busy' THEN now() ELSE last_used_at END \
         WHERE holder_warm_id = $1",
    )
    .bind(warm_id)
    .execute(&mut *tx)
    .await?;
    Ok(res.rows_affected())
}

/// The volumes a warm row holds, ascending id.
pub async fn held_by(pool: &PgPool, warm_id: Uuid) -> anyhow::Result<Vec<VolumeRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM managed_volume WHERE holder_warm_id = $1 ORDER BY id"
    ))
    .bind(warm_id)
    .fetch_all(pool)
    .await?)
}

/// Renews the lease: conditional on id, owner and state `busy`. False = the row was erased or lapsed and returned: cancel the call.
pub async fn heartbeat(
    pool: &PgPool,
    id: Uuid,
    owner: Uuid,
    lease: Duration,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE managed_volume SET lease_until = now() + make_interval(secs => $3) \
         WHERE id = $1 AND owner_instance = $2 AND state = 'busy'",
    )
    .bind(id)
    .bind(owner)
    .bind(secs(lease))
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Releases a call's hold: conditional on id, owner, state `busy` and a provisioned PVC (see [`mark_provisioned`]) -> `ready`, `last_used_at = now()`, owner and lease cleared. False =
/// the row was erased (or lapsed and was returned) meanwhile.
pub async fn release(pool: &PgPool, id: Uuid, owner: Uuid) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE managed_volume SET state = 'ready', last_used_at = now(), owner_instance = NULL, lease_until = NULL \
         WHERE id = $1 AND owner_instance = $2 AND state = 'busy' AND provisioned_at IS NOT NULL",
    )
    .bind(id)
    .bind(owner)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// `busy` rows whose lease lapsed (database clock): the sweep checks whether a labelled pod remains, then calls [`return_to_ready`].
pub async fn lapsed_busy(pool: &PgPool) -> anyhow::Result<Vec<VolumeRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM managed_volume WHERE state = 'busy' AND lease_until < now() ORDER BY created_at, id"
    ))
    .fetch_all(pool)
    .await?)
}

/// `busy` with a lapsed lease, in ONE statement: -> `ready` when the PVC was confirmed (`provisioned_at` set), else -> `erasing`
/// (`unprovisioned`: its creator died before confirming the PVC, which may or may not exist, so the sweep deletes by name). Owner and lease
/// are cleared; `last_used_at` is left alone. Returns the new state; `None` = it was released, renewed or erased meanwhile.
pub async fn return_to_ready(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "UPDATE managed_volume SET owner_instance = NULL, lease_until = NULL, \
            state = CASE WHEN provisioned_at IS NULL THEN 'erasing' ELSE 'ready' END, \
            stop_reason = CASE WHEN provisioned_at IS NULL THEN 'unprovisioned' ELSE stop_reason END \
         WHERE id = $1 AND state = 'busy' AND lease_until < now() RETURNING state",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

/// The creator confirms the PVC exists: conditional on id, owner and state `busy`. False = the row was erased or lapsed meanwhile.
pub async fn mark_provisioned(pool: &PgPool, id: Uuid, owner: Uuid) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE managed_volume SET provisioned_at = COALESCE(provisioned_at, now()) \
         WHERE id = $1 AND owner_instance = $2 AND state = 'busy'",
    )
    .bind(id)
    .bind(owner)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// The creator could not create the PVC: conditional on id and owner, `busy` -> `erasing` (`create_failed`; the sweep deletes by name in
/// case the PVC half exists). False = the row was erased or lapsed meanwhile. A held row has no owner, so a holder is never stopped here;
/// the path is shared with the other erasers anyway.
pub async fn abandon(pool: &PgPool, id: Uuid, owner: Uuid) -> anyhow::Result<bool> {
    let target = EraseTarget {
        filter: "id = $1 AND owner_instance = $2 AND state = 'busy'",
        set: "state = 'erasing', stop_reason = 'create_failed', owner_instance = NULL, lease_until = NULL",
        binds: &[Bind::Id(id), Bind::Id(owner)],
        warm_reason: "volume_erased",
    };
    Ok(erase_on_pool(pool, &target).await?.len() == 1)
}

/// Any non-erasing state -> `erasing` with `reason`; owner and lease are cleared, so a later conditional heartbeat or release returns
/// false. The pod that holds the volume, if any, is stopped first (`volume_erased`). False = already erasing or gone.
pub async fn mark_erasing(pool: &PgPool, id: Uuid, reason: &str) -> anyhow::Result<bool> {
    mark_erasing_attempts(pool, id, reason, HOLDER_RETRIES).await
}

/// [`mark_erasing`] with an explicit attempt budget; tests use 1 to see [`HolderRace`] after a single lost race.
#[doc(hidden)]
pub async fn mark_erasing_attempts(
    pool: &PgPool,
    id: Uuid,
    reason: &str,
    attempts: usize,
) -> anyhow::Result<bool> {
    let target = EraseTarget {
        filter: "id = $1 AND state <> 'erasing'",
        set: "state = 'erasing', stop_reason = $2, owner_instance = NULL, lease_until = NULL",
        binds: &[Bind::Id(id), Bind::Text(reason)],
        warm_reason: "volume_erased",
    };
    let mut conn = pool.acquire().await?;
    Ok(erase_rows_n(&mut conn, &target, attempts).await?.len() == 1)
}

/// Every non-erasing instance of a class -> `erasing` (`reason`, the operator's "delete all"), stopping their holders first. Returns the
/// rows moved.
pub async fn mark_class_erasing(
    pool: &PgPool,
    class: &str,
    reason: &str,
) -> anyhow::Result<Vec<VolumeRow>> {
    let target = EraseTarget {
        filter: "class = $1 AND state <> 'erasing'",
        set: "state = 'erasing', stop_reason = $2, owner_instance = NULL, lease_until = NULL",
        binds: &[Bind::Text(class), Bind::Text(reason)],
        warm_reason: "volume_erased",
    };
    erase_on_pool(pool, &target).await
}

/// Sweep: `ready` rows whose `last_used_at` is older than their class's `idle_days` -> `erasing` (`idle`). Returns the rows moved.
pub async fn stop_idle(pool: &PgPool) -> anyhow::Result<Vec<VolumeRow>> {
    // One statement: the idle condition sits on the target row, so Postgres re-evaluates it after taking the row lock (a release that
    // committed meanwhile moved `last_used_at` and the row is skipped).
    Ok(sqlx::query_as(&format!(
        "UPDATE managed_volume m SET state = 'erasing', stop_reason = 'idle', owner_instance = NULL, lease_until = NULL \
         FROM volume_class c \
         WHERE c.name = m.class AND m.state = 'ready' AND c.idle_days IS NOT NULL \
           AND m.last_used_at + make_interval(days => c.idle_days) < now() \
         RETURNING {COLUMNS_M}"
    ))
    .fetch_all(pool)
    .await?)
}

/// Task-end sweep: `ready` task volumes with no holder, whose task is not running and ended at least the class's `retain_seconds`
/// ago (or no longer exists), -> `erasing` (`task_ended`). A `busy` row (a per-call lease in flight, or a hold) waits for its release
/// and is caught by a later sweep; an `erasing` row is untouched. Reads `task` and `volume_class` only, never `warm_sandbox`: a hold
/// is respected through `holder_warm_id IS NULL` on the row being updated.
pub async fn stop_task_ended(pool: &PgPool) -> anyhow::Result<Vec<VolumeRow>> {
    Ok(sqlx::query_as(&format!(
        "UPDATE managed_volume m SET state = 'erasing', stop_reason = 'task_ended', owner_instance = NULL, lease_until = NULL \
         FROM volume_class c \
         WHERE c.name = m.class AND m.task_id IS NOT NULL AND m.state = 'ready' AND m.holder_warm_id IS NULL \
           AND NOT EXISTS (SELECT 1 FROM task t WHERE t.id = m.task_id \
                 AND (t.status = 'running' OR t.ended_at + make_interval(secs => c.retain_seconds) > now())) \
         RETURNING {COLUMNS_M}"
    ))
    .fetch_all(pool)
    .await?)
}

/// Volumes whose `holder_warm_id` names no `warm_sandbox` row (the hold backstop). Two statements, so no statement touches both
/// tables; a warm row id is only ever named by a hold inside the transaction that inserts it, so a missing row stays missing.
pub async fn orphan_holds(pool: &PgPool) -> anyhow::Result<Vec<VolumeRow>> {
    let held: Vec<VolumeRow> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM managed_volume WHERE holder_warm_id IS NOT NULL ORDER BY id"
    ))
    .fetch_all(pool)
    .await?;
    if held.is_empty() {
        return Ok(held);
    }
    let holders: Vec<Uuid> = held.iter().filter_map(|v| v.holder_warm_id).collect();
    let present: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM warm_sandbox WHERE id = ANY($1)")
        .bind(&holders)
        .fetch_all(pool)
        .await?;
    Ok(held
        .into_iter()
        .filter(|v| v.holder_warm_id.is_some_and(|h| !present.contains(&h)))
        .collect())
}

/// The caller must first confirm that no pod still mounts the volume (`pods_with_volume == 0` on two checks at least 1 s apart): a
/// missing warm row only says the row was deleted, not that its pod is gone. Warm ids are generated once per start attempt and never
/// reused, so an absent row means "deleted without the release" (the holder cannot reappear).
/// Clears the hold of `volume_id` when its holder names no warm row: a `busy` row becomes `ready` (`last_used_at` advances), an
/// `erasing` one stays `erasing`. Conditional on the holder still being the one that was read. False = nothing to clear.
pub async fn clear_orphan_hold(pool: &PgPool, volume_id: Uuid) -> anyhow::Result<bool> {
    let holder: Option<Uuid> = sqlx::query_scalar("SELECT holder_warm_id FROM managed_volume WHERE id = $1")
        .bind(volume_id)
        .fetch_optional(pool)
        .await?
        .flatten();
    let Some(holder) = holder else {
        return Ok(false);
    };
    let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM warm_sandbox WHERE id = $1")
        .bind(holder)
        .fetch_optional(pool)
        .await?;
    if exists.is_some() {
        return Ok(false);
    }
    let res = sqlx::query(
        "UPDATE managed_volume SET holder_warm_id = NULL, owner_instance = NULL, lease_until = NULL, \
            state = CASE WHEN state = 'busy' THEN 'ready' ELSE state END, \
            last_used_at = CASE WHEN state = 'busy' THEN now() ELSE last_used_at END \
         WHERE id = $1 AND holder_warm_id = $2",
    )
    .bind(volume_id)
    .bind(holder)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Every `erasing` row: the sweep deletes its PVC and then [`delete_row`].
pub async fn erasing_rows(pool: &PgPool) -> anyhow::Result<Vec<VolumeRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM managed_volume WHERE state = 'erasing' ORDER BY created_at, id"
    ))
    .fetch_all(pool)
    .await?)
}

/// Deletes a row once its PVC is confirmed gone (404). Only an `erasing` row is deleted.
pub async fn delete_row(pool: &PgPool, id: Uuid) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM managed_volume WHERE id = $1 AND state = 'erasing'")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() == 1)
}

/// Every row id, any state (the orphan check: a PVC whose id is here is not an orphan).
pub async fn all_ids(pool: &PgPool) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar("SELECT id FROM managed_volume")
        .fetch_all(pool)
        .await?)
}

/// Every row's PVC name, any state.
pub async fn pvc_names(pool: &PgPool) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT pvc_name FROM managed_volume")
        .fetch_all(pool)
        .await?)
}

/// A class's instance rows (any state), oldest first (`GET /admin/volumes/:name/instances`).
pub async fn instances(pool: &PgPool, class: &str) -> anyhow::Result<Vec<VolumeRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM managed_volume WHERE class = $1 ORDER BY created_at, id"
    ))
    .bind(class)
    .fetch_all(pool)
    .await?)
}

/// One keyset page of [`instances`]: rows strictly after `after` in `(created_at, id)` order, at most `limit`. The `id` breaks ties of
/// equal creation times, so every row is returned exactly once across pages.
pub async fn instances_page(
    pool: &PgPool,
    class: &str,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> anyhow::Result<Vec<VolumeRow>> {
    let (at, id) = after.unzip();
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM managed_volume WHERE class = $1 \
         AND ($2::timestamptz IS NULL OR (created_at, id) > ($2, $3)) ORDER BY created_at, id LIMIT $4"
    ))
    .bind(class)
    .bind(at)
    .bind(id)
    .bind(limit)
    .fetch_all(pool)
    .await?)
}

/// How many rows are not `erasing` (the `kubeclaw_volume_active` gauge).
pub async fn count_live(pool: &PgPool) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM managed_volume WHERE state <> 'erasing'")
            .fetch_one(pool)
            .await?,
    )
}

/// Erase of a conversation (V10), inside the erase transaction: an idempotent move of its rows to `erasing` (`erased`; an already
/// erasing row keeps its reason and is returned again), no waiting. The pod that holds one of the volumes is stopped first (`erased`;
/// a holder already stopping keeps its reason), after the caller's warm erase. Returns the PVC names, which stay pending until the sweep
/// confirms them gone. Owner and lease are cleared so a busy call's heartbeat finds no row and cancels.
pub async fn erase_conversation(
    tx: &mut PgConnection,
    conversation_id: Uuid,
) -> anyhow::Result<Vec<String>> {
    let target = EraseTarget {
        filter: "conversation_id = $1",
        set: ERASED_SET,
        binds: &[Bind::Id(conversation_id)],
        warm_reason: "erased",
    };
    Ok(pvc_names_of(erase_rows(tx, &target).await?))
}

/// Erase of a principal, as [`erase_conversation`] for every row of the principal (rows of conversations erased earlier included).
pub async fn erase_principal(
    tx: &mut PgConnection,
    principal: Uuid,
) -> anyhow::Result<Vec<String>> {
    let target = EraseTarget {
        filter: "principal = $1",
        set: ERASED_SET,
        binds: &[Bind::Id(principal)],
        warm_reason: "erased",
    };
    Ok(pvc_names_of(erase_rows(tx, &target).await?))
}

const ERASED_SET: &str = "stop_reason = CASE WHEN state = 'erasing' THEN stop_reason ELSE 'erased' END, state = 'erasing', \
    owner_instance = NULL, lease_until = NULL";

fn pvc_names_of(rows: Vec<VolumeRow>) -> Vec<String> {
    rows.into_iter().map(|r| r.pvc_name).collect()
}

// ---------- erasing volumes: the holder pod stops first ----------

/// How many times an erase path starts over when a pod took a hold between its holder read and its volume update.
pub const HOLDER_RETRIES: usize = 3;

/// A hold appeared (a pod started on the volume) in the window between reading the holders and updating the volume, on every one of
/// [`HOLDER_RETRIES`] attempts. Retryable by the caller.
#[derive(Debug)]
pub struct HolderRace;

impl std::fmt::Display for HolderRace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a volume gained a holder while it was being erased")
    }
}

impl std::error::Error for HolderRace {}

enum Bind<'a> {
    Id(Uuid),
    Text(&'a str),
}

/// The volume rows an erase path moves: `filter` is the `WHERE` of the target rows and `set` the `SET` list (both use `binds` as `$1..`);
/// `warm_reason` is the stop reason of a holder that is not already stopping.
struct EraseTarget<'a> {
    filter: &'a str,
    set: &'a str,
    binds: &'a [Bind<'a>],
    warm_reason: &'a str,
}

macro_rules! bind_all {
    ($q:expr, $binds:expr) => {{
        let mut q = $q;
        for b in $binds {
            q = match b {
                Bind::Id(id) => q.bind(*id),
                Bind::Text(t) => q.bind(*t),
            };
        }
        q
    }};
}

async fn erase_on_pool(pool: &PgPool, target: &EraseTarget<'_>) -> anyhow::Result<Vec<VolumeRow>> {
    let mut conn = pool.acquire().await?;
    erase_rows(&mut conn, target).await
}

/// Moves the target volume rows to `erasing` after stopping the pods that hold them. Lock order (a warm row before any volume row, no
/// statement touching both tables): a plain read of the holders, the warm rows `stopping` (locked ascending), then the volume rows
/// locked ascending and updated. A holder the update returns that the read did not see rolls the attempt back (a savepoint inside a
/// caller's transaction) and starts over, at most [`HOLDER_RETRIES`] times. The retries are immediate, with no backoff, on purpose: a
/// lost race means a pod just took a hold, the next read sees it, and sleeping would only lengthen the window inside a caller's
/// transaction.
async fn erase_rows(
    conn: &mut PgConnection,
    target: &EraseTarget<'_>,
) -> anyhow::Result<Vec<VolumeRow>> {
    erase_rows_n(conn, target, HOLDER_RETRIES).await
}

async fn erase_rows_n(
    conn: &mut PgConnection,
    target: &EraseTarget<'_>,
    attempts: usize,
) -> anyhow::Result<Vec<VolumeRow>> {
    for _ in 0..attempts {
        if let Some(rows) = erase_attempt(conn, target).await? {
            return Ok(rows);
        }
    }
    Err(HolderRace.into())
}

async fn erase_attempt(
    conn: &mut PgConnection,
    target: &EraseTarget<'_>,
) -> anyhow::Result<Option<Vec<VolumeRow>>> {
    use sqlx::Connection;
    let mut tx = conn.begin().await?;
    let holders = holders_of(&mut tx, target).await?;
    stop_holders(&mut tx, &holders, target.warm_reason).await?;
    let rows = update_volumes(&mut tx, target).await?;
    if rows
        .iter()
        .filter_map(|r| r.holder_warm_id)
        .any(|h| !holders.contains(&h))
    {
        tx.rollback().await?;
        return Ok(None);
    }
    tx.commit().await?;
    Ok(Some(rows))
}

/// Step 1, unlocked: the warm rows that hold the target volumes.
async fn holders_of(tx: &mut PgConnection, target: &EraseTarget<'_>) -> anyhow::Result<Vec<Uuid>> {
    let sql = format!(
        "SELECT DISTINCT holder_warm_id FROM managed_volume WHERE holder_warm_id IS NOT NULL AND {}",
        target.filter
    );
    let q = bind_all!(sqlx::query_scalar::<_, Uuid>(&sql), target.binds);
    Ok(q.fetch_all(&mut *tx).await?)
}

/// Step 2: lock the holders ascending, then move those not already stopping to `stopping` (a holder already stopping keeps its reason).
async fn stop_holders(tx: &mut PgConnection, holders: &[Uuid], reason: &str) -> anyhow::Result<()> {
    if holders.is_empty() {
        return Ok(());
    }
    sqlx::query("SELECT id FROM warm_sandbox WHERE id = ANY($1) ORDER BY id FOR UPDATE")
        .bind(holders)
        .fetch_all(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE warm_sandbox SET state = 'stopping', stop_reason = $2, owner_instance = NULL, lease_until = NULL \
         WHERE id = ANY($1) AND state <> 'stopping'",
    )
    .bind(holders)
    .bind(reason)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Step 3: lock the target volume rows ascending, then move them.
async fn update_volumes(
    tx: &mut PgConnection,
    target: &EraseTarget<'_>,
) -> anyhow::Result<Vec<VolumeRow>> {
    let lock = format!(
        "SELECT id FROM managed_volume WHERE {} ORDER BY id FOR UPDATE",
        target.filter
    );
    bind_all!(sqlx::query_scalar::<_, Uuid>(&lock), target.binds)
        .fetch_all(&mut *tx)
        .await?;
    let sql = format!(
        "UPDATE managed_volume SET {} WHERE {} RETURNING {COLUMNS}",
        target.set, target.filter
    );
    let q = bind_all!(sqlx::query_as::<_, VolumeRow>(&sql), target.binds);
    Ok(q.fetch_all(&mut *tx).await?)
}

/// The newest `kubeclaw_restore` row (the marker `restore.sh` writes; migration 0094, docs/specs/2026-12-01-v2-data-governance.md 9.1).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct RestoreMarker {
    pub id: i64,
    pub restored_at: DateTime<Utc>,
    pub dump: Option<String>,
    pub released_at: Option<DateTime<Utc>>,
    pub released_by: Option<Uuid>,
}

/// The restore hold on orphan-PVC deletion (spec 9.3): `Some` while the row with the GREATEST id has `released_at` NULL, `None` when
/// the table is empty or that newest row is released. Older rows never matter (old released or unreleased rows, repeated restores). A
/// database error is returned as `Err`: the caller must treat it as held (fail closed).
pub async fn restore_hold(pool: &PgPool) -> anyhow::Result<Option<RestoreMarker>> {
    let newest = newest_restore_marker(pool).await?;
    Ok(newest.filter(|m| m.released_at.is_none()))
}

/// The row with the greatest id, released or not; `None` for an empty table. Errors are surfaced.
pub async fn newest_restore_marker(pool: &PgPool) -> anyhow::Result<Option<RestoreMarker>> {
    Ok(sqlx::query_as(
        "SELECT id, restored_at, dump, released_at, released_by FROM kubeclaw_restore ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?)
}

/// Releases the hold the caller READ (`marker_id`, from [`restore_hold`]): stamps `released_at` and `released_by` on that row only if it
/// is still the newest (greatest id) and still unreleased. `false` = that marker no longer holds (released meanwhile, or a newer
/// restore added a newer marker that the caller has not reviewed): the caller answers `409`.
pub async fn release_restore_hold(pool: &PgPool, actor: crate::PrincipalId, marker_id: i64) -> anyhow::Result<bool> {
    let n = sqlx::query(
        "UPDATE kubeclaw_restore SET released_at = now(), released_by = $1 \
         WHERE id = $2 AND id = (SELECT max(id) FROM kubeclaw_restore) AND released_at IS NULL",
    )
    .bind(actor.0)
    .bind(marker_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n == 1)
}
