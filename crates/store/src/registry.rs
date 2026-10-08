//! Registry writes for tool, capability and channel manifests (spec
//! docs/specs/2026-09-24-v2-registry-manifests.md, R9). `put_*` upserts by
//! name/type (R2); `get_*`/`list_*`/`delete_*` are plain reads/deletes.
//! Sibling to `identity.rs`/`capability.rs`'s pattern: this module only
//! queries and writes rows -- it does not authorize, validate against a
//! JSON Schema, or log a change. Those are the admin routes' job
//! (crates/coordinator/src/admin/).
//!
//! The turn loop's own per-turn reads (`turn/tools.rs`,
//! `kubeclaw_store::capability::load_all_capability_manifests`,
//! `turn/hooks.rs`) are UNCHANGED by this module and keep reading these
//! same tables directly -- R6 (no cache) means a `put_*` here is visible
//! on the very next turn with no restart.
//!
//! `serde_json::Value` is bound/fetched directly for the `jsonb` columns
//! (not cast to `::text`), the same pattern `conversation.rs` already uses
//! in this crate -- unlike the coordinator crate, this crate's `sqlx`
//! dependency already carries the "json" feature.

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::BTreeSet;

fn default_json_object() -> serde_json::Value {
    serde_json::json!({})
}

/// What a manifest may call through the workload gateway (spec §4.2).
///
/// `deny_unknown_fields` means adding a field needs a coordinated rollout: an
/// older binary reading a manifest that carries the newer key treats it as
/// "declares nothing" (fail-closed, with a `warn!`), not as an ignored extra.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Uses {
    #[serde(default)]
    pub llm: bool,
    /// May call `POST /v1/embeddings` through the workload gateway (G4). Omitted from the
    /// serialised JSONB when false, so manifests that do not declare it are unchanged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub embeddings: bool,
    /// May call `POST /v1/chat/completions` through the workload gateway (G4b). Omitted from the
    /// serialised JSONB when false, so manifests that do not declare it are unchanged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub chat: bool,
    /// May report background tasks through `_meta["kubeclaw/task"]` (G5b). Capability manifests only
    /// (the tool schema refuses it). Omitted from the serialised JSONB when false. NOT a gateway target,
    /// so `is_empty` ignores it: declaring `tasks` alone mints no turn delegation (spec R4).
    #[serde(default, skip_serializing_if = "is_false")]
    pub tasks: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl Uses {
    pub fn is_empty(&self) -> bool {
        !self.llm && !self.embeddings && !self.chat && self.capabilities.is_empty()
    }
}

/// Decode a `uses` JSONB read from the DB. A malformed value fails closed
/// (declares nothing) but is logged, so a corrupt row is visible to an
/// operator rather than silently stripping a manifest's authority.
pub fn uses_from_db(kind: &str, name: &str, value: serde_json::Value) -> Uses {
    serde_json::from_value(value).unwrap_or_else(|e| {
        tracing::warn!(
            manifest_kind = kind, manifest = ?name, error = %e,
            "malformed uses JSONB; treating as declaring nothing"
        );
        Uses::default()
    })
}

/// A groups filter: `prefixes` and `sources` are independent dimensions, each
/// absent = unrestricted (spec §3.2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefixes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GroupsDecl {
    Flag(bool),
    Filter(GroupFilter),
}

/// What a manifest declares it wants to learn about the charged principal
/// (spec §3.2). Absent/NULL declares nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityClaimsDecl {
    #[serde(default)]
    pub username: bool,
    #[serde(default)]
    pub email: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<GroupsDecl>,
}

/// Spec §4.6 normal form of a groups declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupsForm {
    None,
    All,
    Filtered {
        prefixes: Option<BTreeSet<String>>,
        sources: Option<BTreeSet<String>>,
    },
}

impl IdentityClaimsDecl {
    pub fn groups_form(&self) -> GroupsForm {
        match &self.groups {
            None | Some(GroupsDecl::Flag(false)) => GroupsForm::None,
            Some(GroupsDecl::Flag(true)) => GroupsForm::All,
            Some(GroupsDecl::Filter(f)) => {
                // The admin route refuses a filter with neither key; a row that got
                // here anyway (seed, hand edit) discloses nothing, never everything.
                if f.prefixes.is_none() && f.sources.is_none() {
                    return GroupsForm::None;
                }
                GroupsForm::Filtered {
                    prefixes: f.prefixes.as_ref().map(|v| v.iter().cloned().collect()),
                    sources: f.sources.as_ref().map(|v| v.iter().cloned().collect()),
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.username && !self.email && self.groups_form() == GroupsForm::None
    }
}

/// Decode an `identity_claims` JSONB read from the DB. SQL NULL declares nothing;
/// a malformed value fails closed (declares nothing) but is logged, so a corrupt
/// row is visible to an operator rather than silently stripping a declaration.
pub fn identity_claims_from_db(
    kind: &str,
    name: &str,
    value: Option<serde_json::Value>,
) -> Option<IdentityClaimsDecl> {
    let value = value?;
    match serde_json::from_value(value) {
        Ok(decl) => Some(decl),
        Err(e) => {
            tracing::warn!(
                manifest_kind = kind, manifest = ?name, error = %e,
                "malformed identity_claims JSONB; treating as declaring nothing"
            );
            None
        }
    }
}

/// A tool's `background: { deadline_seconds }` declaration (G5c): the tool always runs as a detached Job.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BackgroundDecl {
    pub deadline_seconds: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolManifest {
    pub name: String,
    pub image: String,
    pub description: String,
    pub args_json_schema: serde_json::Value,
    #[serde(default)]
    pub credentials: Vec<String>,
    #[serde(default = "default_json_object")]
    pub resources: serde_json::Value,
    pub timeout_seconds: i32,
    pub needs_workspace: bool,
    #[serde(default)]
    pub uses: Uses,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_claims: Option<IdentityClaimsDecl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<BackgroundDecl>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CapabilityManifest {
    pub name: String,
    pub image: String,
    pub endpoint: String,
    #[serde(default)]
    pub credentials: Vec<String>,
    #[serde(default)]
    pub hooks: Vec<String>,
    #[serde(default)]
    pub uses: Uses,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_claims: Option<IdentityClaimsDecl>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChannelManifest {
    #[serde(rename = "type")]
    pub type_: String,
    pub image: String,
    pub credential_mode: String,
    pub verification: String,
    #[serde(default = "default_json_object")]
    pub features: serde_json::Value,
    #[serde(default)]
    pub allowed_entries: Vec<String>,
    /// New, nullable (risk 97 gap-closure): the signed_webhook vendor
    /// shape. `None` for every none/oidc_jwt/matrix_event row -- the DB
    /// CHECK (migration 0024) enforces it is `Some` iff `verification ==
    /// "signed_webhook"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_config: Option<serde_json::Value>,
}

/// The outcome of a `put_*` upsert: whether the row was freshly created, or
/// an existing one was replaced -- and if replaced, the credential set it
/// had BEFORE this write (R2: an update logs old and new credential sets
/// whenever they differ; this module supplies the "old" half, which is
/// otherwise unrecoverable once the row is overwritten).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutOutcome {
    Created,
    Updated {
        old_credentials: Vec<String>,
        old_identity_claims: Option<IdentityClaimsDecl>,
    },
}

/// The outcome of `put_channel`: like `PutOutcome`, but carries the OLD
/// `credential_mode`/`verification` on an update rather than a credential
/// set -- `channel_manifest` has no `credentials` column, but a change to
/// either of these two DOES take effect for every existing
/// `channel_instance` of this type on the very next turn (R2's "an update
/// logs old and new" applies here just as much as to a credential set).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelPutOutcome {
    Created,
    Updated {
        old_credential_mode: String,
        old_verification: String,
    },
}

/// A `delete_channel` was refused because a `channel_instance` row still
/// references this type via its FK (R7). The row was NOT deleted.
#[derive(Debug)]
pub struct InUse(pub String);

impl std::fmt::Display for InUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} is still referenced by a channel_instance", self.0)
    }
}

impl std::error::Error for InUse {}

// ---------- tool_manifest ----------

pub async fn put_tool(pool: &PgPool, m: &ToolManifest) -> anyhow::Result<PutOutcome> {
    let mut tx = pool.begin().await?;
    // Transaction-scoped advisory lock, keyed on kind + name, taken BEFORE
    // the read below: under READ COMMITTED, two concurrent put_tool calls
    // for the same name could otherwise both read the same stale
    // pre-image (the audit log then misses a credential change) or both
    // read no row at all and both report Created. Serialising writers on
    // this name closes both races; auto-released on commit/rollback, no
    // explicit unlock needed. Distinct prefix per kind so a tool and a
    // capability that happen to share a name don't serialise against each
    // other.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("tool:{}", m.name))
        .execute(&mut *tx)
        .await?;
    let existing: Option<(Vec<String>, Option<serde_json::Value>)> =
        sqlx::query_as("SELECT credentials, identity_claims FROM tool_manifest WHERE name = $1")
            .bind(&m.name)
            .fetch_optional(&mut *tx)
            .await?;
    sqlx::query(
        "INSERT INTO tool_manifest
            (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, uses, identity_claims, background_deadline_seconds)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
         ON CONFLICT (name) DO UPDATE SET
            image = EXCLUDED.image, description = EXCLUDED.description,
            args_json_schema = EXCLUDED.args_json_schema, credentials = EXCLUDED.credentials,
            resources = EXCLUDED.resources, timeout_seconds = EXCLUDED.timeout_seconds,
            needs_workspace = EXCLUDED.needs_workspace, uses = EXCLUDED.uses,
            identity_claims = EXCLUDED.identity_claims,
            background_deadline_seconds = EXCLUDED.background_deadline_seconds",
    )
    .bind(&m.name)
    .bind(&m.image)
    .bind(&m.description)
    .bind(&m.args_json_schema)
    .bind(&m.credentials)
    .bind(&m.resources)
    .bind(m.timeout_seconds)
    .bind(m.needs_workspace)
    .bind(serde_json::to_value(&m.uses)?)
    .bind(m.identity_claims.as_ref().map(serde_json::to_value).transpose()?)
    .bind(m.background.map(|b| i32::try_from(b.deadline_seconds)).transpose()?)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(match existing {
        Some((old_credentials, old_claims)) => PutOutcome::Updated {
            old_credentials,
            old_identity_claims: identity_claims_from_db("tool", &m.name, old_claims),
        },
        None => PutOutcome::Created,
    })
}

type ToolRow = (
    String,
    String,
    String,
    serde_json::Value,
    Vec<String>,
    serde_json::Value,
    i32,
    bool,
    serde_json::Value,
    Option<serde_json::Value>,
    Option<i32>,
);

fn tool_from_row(row: ToolRow) -> ToolManifest {
    let (
        name,
        image,
        description,
        args_json_schema,
        credentials,
        resources,
        timeout_seconds,
        needs_workspace,
        uses,
        identity_claims,
        background_deadline_seconds,
    ) = row;
    let uses = uses_from_db("tool", &name, uses);
    let identity_claims = identity_claims_from_db("tool", &name, identity_claims);
    // The table CHECK keeps this in range; a value that is not (a hand edit) is loud, never silently "foreground".
    let background = background_deadline_seconds.and_then(|d| match u32::try_from(d) {
        Ok(deadline_seconds) => Some(BackgroundDecl { deadline_seconds }),
        Err(_) => {
            tracing::warn!(tool = ?name, value = d, "a tool row carries an out-of-range background_deadline_seconds; ignoring the declaration");
            None
        }
    });
    ToolManifest {
        name,
        image,
        description,
        args_json_schema,
        credentials,
        resources,
        timeout_seconds,
        needs_workspace,
        uses,
        identity_claims,
        background,
    }
}

const TOOL_COLUMNS: &str =
    "name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, uses, identity_claims, background_deadline_seconds";

pub async fn get_tool(pool: &PgPool, name: &str) -> anyhow::Result<Option<ToolManifest>> {
    let row: Option<ToolRow> = sqlx::query_as(&format!(
        "SELECT {TOOL_COLUMNS} FROM tool_manifest WHERE name = $1"
    ))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(tool_from_row))
}

pub async fn list_tools(pool: &PgPool) -> anyhow::Result<Vec<ToolManifest>> {
    let rows: Vec<ToolRow> = sqlx::query_as(&format!(
        "SELECT {TOOL_COLUMNS} FROM tool_manifest ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(tool_from_row).collect())
}

/// Tools are referenced only by allow-only grant strings (`tool:<name>`),
/// never by a foreign key (R7) -- a dangling grant grants nothing, so this
/// delete is always safe and never returns `InUse`.
pub async fn delete_tool(pool: &PgPool, name: &str) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM tool_manifest WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() == 1)
}

// ---------- capability_manifest ----------

pub async fn put_capability(pool: &PgPool, m: &CapabilityManifest) -> anyhow::Result<PutOutcome> {
    let mut tx = pool.begin().await?;
    // See put_tool's identical lock for why -- same create/update races,
    // same fix, distinct key prefix so tool and capability names never
    // serialise against each other.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("capability:{}", m.name))
        .execute(&mut *tx)
        .await?;
    let existing: Option<(Vec<String>, Option<serde_json::Value>)> = sqlx::query_as(
        "SELECT credentials, identity_claims FROM capability_manifest WHERE name = $1",
    )
    .bind(&m.name)
    .fetch_optional(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses, identity_claims)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (name) DO UPDATE SET
            image = EXCLUDED.image, endpoint = EXCLUDED.endpoint,
            credentials = EXCLUDED.credentials, hooks = EXCLUDED.hooks,
            uses = EXCLUDED.uses, identity_claims = EXCLUDED.identity_claims",
    )
    .bind(&m.name)
    .bind(&m.image)
    .bind(&m.endpoint)
    .bind(&m.credentials)
    .bind(&m.hooks)
    .bind(serde_json::to_value(&m.uses)?)
    .bind(m.identity_claims.as_ref().map(serde_json::to_value).transpose()?)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(match existing {
        Some((old_credentials, old_claims)) => PutOutcome::Updated {
            old_credentials,
            old_identity_claims: identity_claims_from_db("capability", &m.name, old_claims),
        },
        None => PutOutcome::Created,
    })
}

type CapabilityRow = (
    String,
    String,
    String,
    Vec<String>,
    Vec<String>,
    serde_json::Value,
    Option<serde_json::Value>,
);

fn capability_from_row(row: CapabilityRow) -> CapabilityManifest {
    let (name, image, endpoint, credentials, hooks, uses, identity_claims) = row;
    let uses = uses_from_db("capability", &name, uses);
    let identity_claims = identity_claims_from_db("capability", &name, identity_claims);
    CapabilityManifest {
        name,
        image,
        endpoint,
        credentials,
        hooks,
        uses,
        identity_claims,
    }
}

const CAPABILITY_COLUMNS: &str = "name, image, endpoint, credentials, hooks, uses, identity_claims";

pub async fn get_capability(
    pool: &PgPool,
    name: &str,
) -> anyhow::Result<Option<CapabilityManifest>> {
    let row: Option<CapabilityRow> = sqlx::query_as(&format!(
        "SELECT {CAPABILITY_COLUMNS} FROM capability_manifest WHERE name = $1"
    ))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(capability_from_row))
}

pub async fn list_capabilities(pool: &PgPool) -> anyhow::Result<Vec<CapabilityManifest>> {
    let rows: Vec<CapabilityRow> = sqlx::query_as(&format!(
        "SELECT {CAPABILITY_COLUMNS} FROM capability_manifest ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(capability_from_row).collect())
}

/// The longest name in `candidates` that is a registered capability, if any.
pub async fn longest_registered_capability(
    pool: &PgPool,
    candidates: &[String],
) -> anyhow::Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT name FROM capability_manifest WHERE name = ANY($1) ORDER BY length(name) DESC LIMIT 1",
    )
    .bind(candidates)
    .fetch_optional(pool)
    .await?)
}

/// Same R7 reasoning as `delete_tool`: capabilities are referenced only by
/// allow-only `capability:<name>` grant strings, never by a foreign key.
pub async fn delete_capability(pool: &PgPool, name: &str) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM capability_manifest WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() == 1)
}

// ---------- channel_manifest ----------

pub async fn put_channel(pool: &PgPool, m: &ChannelManifest) -> anyhow::Result<ChannelPutOutcome> {
    let mut tx = pool.begin().await?;
    // See put_tool's identical lock for why -- same create/update races,
    // same fix, distinct key prefix so a channel type never serialises
    // against a tool/capability name.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel:{}", m.type_))
        .execute(&mut *tx)
        .await?;
    // channel_manifest carries no `credentials` column (0003_registry.sql),
    // but `credential_mode`/`verification` are exactly as load-bearing: a
    // change to either takes effect for every existing `channel_instance`
    // of this type on the very next turn, so the OLD values are read here,
    // under the lock, in the same transaction -- otherwise unrecoverable
    // once the row is overwritten.
    let existing: Option<(String, String)> = sqlx::query_as(
        "SELECT credential_mode, verification FROM channel_manifest WHERE type = $1",
    )
    .bind(&m.type_)
    .fetch_optional(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries, verification_config)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (type) DO UPDATE SET
            image = EXCLUDED.image, credential_mode = EXCLUDED.credential_mode,
            verification = EXCLUDED.verification, features = EXCLUDED.features,
            allowed_entries = EXCLUDED.allowed_entries,
            verification_config = EXCLUDED.verification_config",
    )
    .bind(&m.type_)
    .bind(&m.image)
    .bind(&m.credential_mode)
    .bind(&m.verification)
    .bind(&m.features)
    .bind(&m.allowed_entries)
    .bind(&m.verification_config)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(match existing {
        Some((old_credential_mode, old_verification)) => ChannelPutOutcome::Updated {
            old_credential_mode,
            old_verification,
        },
        None => ChannelPutOutcome::Created,
    })
}

type ChannelRow = (
    String,
    String,
    String,
    String,
    serde_json::Value,
    Vec<String>,
    Option<serde_json::Value>,
);

fn channel_from_row(row: ChannelRow) -> ChannelManifest {
    let (
        type_,
        image,
        credential_mode,
        verification,
        features,
        allowed_entries,
        verification_config,
    ) = row;
    ChannelManifest {
        type_,
        image,
        credential_mode,
        verification,
        features,
        allowed_entries,
        verification_config,
    }
}

const CHANNEL_COLUMNS: &str =
    "type, image, credential_mode, verification, features, allowed_entries, verification_config";

pub async fn get_channel(pool: &PgPool, type_: &str) -> anyhow::Result<Option<ChannelManifest>> {
    let row: Option<ChannelRow> = sqlx::query_as(&format!(
        "SELECT {CHANNEL_COLUMNS} FROM channel_manifest WHERE type = $1"
    ))
    .bind(type_)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(channel_from_row))
}

pub async fn list_channels(pool: &PgPool) -> anyhow::Result<Vec<ChannelManifest>> {
    let rows: Vec<ChannelRow> = sqlx::query_as(&format!(
        "SELECT {CHANNEL_COLUMNS} FROM channel_manifest ORDER BY type"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(channel_from_row).collect())
}

/// R7: `channel_instance.type` is a foreign key to `channel_manifest.type`
/// with no cascade (0003_registry.sql). A still-referenced channel manifest
/// must not be deletable -- the FK violation (SQLSTATE 23503) is caught and
/// mapped to `InUse`, and the row survives (the failed statement's effects
/// are simply never applied; no explicit rollback needed for a single
/// auto-committed statement).
pub async fn delete_channel(pool: &PgPool, type_: &str) -> anyhow::Result<bool> {
    let result = sqlx::query("DELETE FROM channel_manifest WHERE type = $1")
        .bind(type_)
        .execute(pool)
        .await;
    match result {
        Ok(res) => Ok(res.rows_affected() == 1),
        Err(sqlx::Error::Database(db_err)) if db_err.code().as_deref() == Some("23503") => {
            Err(InUse(type_.to_string()).into())
        }
        Err(e) => Err(e.into()),
    }
}

// ---------- channel_instance (registry cycle 2, A4/A17) ----------

use sha2::{Digest, Sha256};

/// The ONE hashing function every credential-bearing call site uses: this
/// module's mint/rotate below, and
/// `crate::channel::auth::verify_channel_credential`'s hash-compare in the
/// coordinator crate (Task 5), and `seed-e2e-fixture` (Task 6). Two
/// independent implementations of "how a credential becomes a digest"
/// would be a silent way for the two to drift.
pub fn hash_credential(secret: &str) -> String {
    format!("{:x}", Sha256::digest(secret.as_bytes()))
}

/// High-entropy, machine-generated bearer credential -- the identical
/// construction `SessionStore::issue` (crates/coordinator/src/admin/
/// mod.rs) and the pre-cycle-2 `seed-e2e-fixture` already use for a
/// bearer secret: two concatenated v4 UUIDs in their `.simple()` (no
/// dashes) hex form is 64 lowercase hex characters of randomness with no
/// new dependency. Never stored directly -- always through
/// `hash_credential` first.
fn generate_credential() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ChannelInstance {
    pub id: String,
    #[serde(rename = "type")]
    pub type_: String,
    pub config: serde_json::Value,
    /// New, nullable: the per-install signing secret (a broker `Verify`
    /// catalog entry id) and expected namespace value. Both `None` for
    /// every non-signed_webhook instance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_credential: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_namespace: Option<String>,
}

/// The outcome of `put_channel_instance` (A4): a fresh instance gets a
/// freshly minted credential, returned exactly once, here. An update to an
/// existing instance's `config` never mints, returns, or changes a
/// credential -- only `rotate_channel_instance_credential` does that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelInstancePutOutcome {
    Created { credential: String },
    Updated,
}

/// `put_channel_instance` was refused because `id` already exists under a
/// DIFFERENT `type` (A4: "changing type on update returns 409" -- identities
/// and schedules are keyed to the instance, and silently reassigning its
/// type would strand them against a channel adapter that no longer matches).
#[derive(Debug)]
pub struct TypeChanged {
    pub id: String,
    pub existing_type: String,
    pub attempted_type: String,
}

impl std::fmt::Display for TypeChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "channel_instance {:?} already exists with type {:?}; cannot change it to {:?} via PUT",
            self.id, self.existing_type, self.attempted_type
        )
    }
}
impl std::error::Error for TypeChanged {}

/// `delete_channel_instance` was refused because a `schedule` row still
/// references this instance (A4). Checked via an explicit
/// `SELECT EXISTS(...)`, not a foreign-key violation: migration 0008
/// dropped `schedule.channel_instance_id`'s FK entirely, so there is no FK
/// error for this delete to catch.
#[derive(Debug)]
pub struct ScheduleInUse(pub String);

impl std::fmt::Display for ScheduleInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} is still referenced by a schedule", self.0)
    }
}
impl std::error::Error for ScheduleInUse {}

/// Upserts `channel_instance` by id (A4). Locked on `channel_instance:<id>`
/// for the same create/update-race reason `put_tool`'s advisory lock
/// exists -- two concurrent PUTs of a brand-new id must not both decide
/// "Created" and mint two different credentials while only one row
/// survives.
///
/// R-SW4: `verification_credential`/`verification_namespace` are
/// overwritten UNCONDITIONALLY on every call, create or update -- exactly
/// like `config`, a PUT here is a full replace, never a partial patch.
/// Passing `None` for either on an UPDATE always clears whatever secret
/// was stored, even if the previous row had one. This is safe only
/// because the one caller, `channel_instance_routes::put_channel_instance_route`,
/// refuses the request with 400 before ever reaching this function
/// whenever the instance's channel type has `verification ==
/// "signed_webhook"` and either field is absent from the request body --
/// so a PUT that would silently clear a working signing secret on a
/// signed_webhook instance can never reach here. Any future caller that
/// bypasses that route must preserve the same invariant itself, or
/// re-fetch and re-pass the existing values rather than passing `None`.
pub async fn put_channel_instance(
    pool: &PgPool,
    id: &str,
    type_: &str,
    config: &serde_json::Value,
    verification_credential: Option<&str>,
    verification_namespace: Option<&str>,
) -> anyhow::Result<ChannelInstancePutOutcome> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel_instance:{id}"))
        .execute(&mut *tx)
        .await?;

    let existing: Option<String> =
        sqlx::query_scalar("SELECT type FROM channel_instance WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;

    match existing {
        Some(existing_type) => {
            if existing_type != type_ {
                return Err(TypeChanged {
                    id: id.to_string(),
                    existing_type,
                    attempted_type: type_.to_string(),
                }
                .into());
            }
            // Both new columns are written every call, same cadence as
            // `config` -- rotating a signing secret is "PUT again with the
            // new verification_credential", never a separate rotate verb
            // (unlike the machine-generated bearer credential, which has
            // its own `rotate_channel_instance_credential`).
            sqlx::query(
                "UPDATE channel_instance SET config = $2, verification_credential = $3, \
                 verification_namespace = $4 WHERE id = $1",
            )
            .bind(id)
            .bind(config)
            .bind(verification_credential)
            .bind(verification_namespace)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(ChannelInstancePutOutcome::Updated)
        }
        None => {
            let credential = generate_credential();
            let hashed = hash_credential(&credential);
            sqlx::query(
                "INSERT INTO channel_instance \
                 (id, type, config, credential_ref, verification_credential, verification_namespace) \
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(id)
            .bind(type_)
            .bind(config)
            .bind(&hashed)
            .bind(verification_credential)
            .bind(verification_namespace)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(ChannelInstancePutOutcome::Created { credential })
        }
    }
}

type ChannelInstanceRow = (
    String,
    String,
    serde_json::Value,
    Option<String>,
    Option<String>,
);

fn channel_instance_from_row(row: ChannelInstanceRow) -> ChannelInstance {
    let (id, type_, config, verification_credential, verification_namespace) = row;
    ChannelInstance {
        id,
        type_,
        config,
        verification_credential,
        verification_namespace,
    }
}

const CHANNEL_INSTANCE_COLUMNS: &str =
    "id, type, config, verification_credential, verification_namespace";

pub async fn get_channel_instance(
    pool: &PgPool,
    id: &str,
) -> anyhow::Result<Option<ChannelInstance>> {
    let row: Option<ChannelInstanceRow> = sqlx::query_as(&format!(
        "SELECT {CHANNEL_INSTANCE_COLUMNS} FROM channel_instance WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(channel_instance_from_row))
}

pub async fn list_channel_instances(pool: &PgPool) -> anyhow::Result<Vec<ChannelInstance>> {
    let rows: Vec<ChannelInstanceRow> = sqlx::query_as(&format!(
        "SELECT {CHANNEL_INSTANCE_COLUMNS} FROM channel_instance ORDER BY id"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(channel_instance_from_row).collect())
}

/// Mints a fresh credential for an existing instance and stores its hash;
/// the OLD hash is simply overwritten, so the old plaintext credential
/// stops verifying immediately (A4: "the old one is invalid immediately").
/// `Ok(None)` if `id` does not exist -- callers map that to 404, not 500.
pub async fn rotate_channel_instance_credential(
    pool: &PgPool,
    id: &str,
) -> anyhow::Result<Option<String>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel_instance:{id}"))
        .execute(&mut *tx)
        .await?;

    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if !exists {
        return Ok(None);
    }

    let credential = generate_credential();
    let hashed = hash_credential(&credential);
    sqlx::query("UPDATE channel_instance SET credential_ref = $2 WHERE id = $1")
        .bind(id)
        .bind(&hashed)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(credential))
}

/// Deletes `channel_instance` and every `role_binding` whose subject is it
/// (A4: `role_binding.subject_id` carries no FK -- 0002_rbac.sql's
/// deliberate polymorphic-reference design -- so a reused id would
/// otherwise silently inherit a stale ceiling from bindings nobody meant
/// to keep). Refuses with `ScheduleInUse` while any `schedule` row still
/// references this instance -- checked and refused BEFORE either delete
/// runs, inside the same transaction, so a live schedule can never observe
/// its channel_instance's bindings vanish out from under it.
///
/// Fix round 1 (TOCTOU): the EXISTS-schedule check above and this whole
/// delete run under the `channel_instance:<id>` advisory lock taken at the
/// top of this function. That lock is what actually closes the race, not
/// the transaction boundary alone -- `crate::schedule::create_schedule`
/// takes the SAME lock (same key derivation) before its own INSERT, so a
/// concurrent schedule creation for this instance is serialized against
/// this delete rather than merely reading a stale "not in use" verdict:
/// either it commits first and this function's EXISTS check sees it and
/// refuses, or this delete commits first and that insert targets an id
/// that's already gone. Before this fix, `create_schedule` took no lock at
/// all (`schedule.channel_instance_id` carries no FK -- migration 0008
/// dropped it), so a schedule could be inserted in the window between the
/// EXISTS check and this transaction's commit, becoming exactly the kind
/// of orphaned reference this check exists to prevent.
///
/// Cancelled schedules (G2) do not count: their rows are kept but can never
/// fire. A *failed* schedule still blocks -- cancel it with
/// `kubeclaw-admin schedule cancel` first.
pub async fn delete_channel_instance(pool: &PgPool, id: &str) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel_instance:{id}"))
        .execute(&mut *tx)
        .await?;

    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if !exists {
        return Ok(false);
    }

    let has_schedule: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM schedule WHERE channel_instance_id = $1 AND cancelled_at IS NULL)")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if has_schedule {
        return Err(ScheduleInUse(id.to_string()).into());
    }

    sqlx::query(
        "DELETE FROM role_binding WHERE subject_kind = 'channel_instance' AND subject_id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;

    sqlx::query("DELETE FROM channel_instance WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(true)
}
