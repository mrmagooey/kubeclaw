//! Dispatch-time resolution of the services a tool call uses (spec 5.1). Nothing here reads or holds a secret VALUE: it decides which
//! signed descriptors a tool Job's broker token will carry, and refuses (before any Job exists) when a service is not usable by this
//! turn's principal. Per-user credentials (templates, own services) are minted only for a DIRECT turn, an enabled user who has keyed
//! the service, and (user-owned services only) a boundary policy that is present and admits the host (P8, P4).

use std::collections::BTreeSet;
use std::sync::Arc;

use kubeclaw_broker::service_policy::ServicePolicy;
use kubeclaw_broker::token::{ServicePosition, SvcDescriptor, SvcSecret, MAX_SVC_DESCRIPTORS};
use kubeclaw_broker::Catalog;
use kubeclaw_store::secret_meta::{self, SecretMode};
use kubeclaw_store::service::{self, ServiceRow, ServiceScope, ServiceStatus};
use sqlx::PgPool;
use uuid::Uuid;

use crate::jobs::ServiceGrant;
use crate::secrets::service_spec::valid_service_name;

/// Where a turn came from, carried from `admit` into the turn (spec 5.1). `direct` is true only when the adapter declared the
/// admitting conversation DIRECT (fail closed: unspecified, group and unknown kinds are not). Scheduled turns and task follow-ups are
/// never direct.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TurnOrigin {
    pub direct: bool,
}

impl TurnOrigin {
    pub const fn direct() -> Self {
        Self { direct: true }
    }
    pub const fn not_direct() -> Self {
        Self { direct: false }
    }
}

/// What dispatch needs besides the pool: the static catalog (an id found there is never a service), the boundary policy (`None` =
/// user-owned services disabled) and the broker origin tools reach (`http://broker.<ns>.svc.cluster.local:8443`).
#[derive(Clone, Default)]
pub struct ServiceContext {
    pub catalog: Arc<Catalog>,
    pub policy: Option<Arc<ServicePolicy>>,
    pub broker_base_url: String,
}

impl ServiceContext {
    /// `<broker origin>/s/<service uuid>`; `None` when no broker origin is configured.
    pub fn service_url(&self, id: Uuid) -> Option<String> {
        let base = self.broker_base_url.trim_end_matches('/');
        (!base.is_empty()).then(|| format!("{base}/s/{id}"))
    }
}

/// The header's `deps`: a borrowed pool and context, cheap to build per call.
pub struct ResolveDeps<'a> {
    pub pool: &'a PgPool,
    pub ctx: &'a ServiceContext,
}

impl<'a> ResolveDeps<'a> {
    pub fn new(pool: &'a PgPool, ctx: &'a ServiceContext) -> Self {
        Self { pool, ctx }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// The user has not stored a key for this service.
    NotKeyed { name: String },
    /// The service awaits admin approval.
    Pending { name: String },
    /// Disabled, rejected, deleting, the user disabled, no boundary policy admitting it, or the store failed (fail closed).
    Unavailable { name: String },
    /// A per-user credential outside a DIRECT conversation.
    NeedsDirect { name: String },
    /// No such service among the caller's own and the usable templates (or a missing `service` argument: empty name).
    Unknown { name: String },
}

impl ResolveError {
    /// The model-visible tool error (spec 5.1). Contains a service NAME the caller already supplied or the manifest declared, never a
    /// host, id or secret.
    pub fn user_message(&self) -> String {
        match self {
            Self::NotKeyed { name } => {
                format!("This needs your key for {name} \u{2014} in a direct message send `/secret {name}`")
            }
            Self::Pending { name } => format!("{name} is awaiting admin approval"),
            Self::Unavailable { name } => format!("{name} is not available"),
            Self::NeedsDirect { name } => format!("{name} needs a direct conversation"),
            Self::Unknown { name } if name.is_empty() => {
                "this tool needs a `service` argument naming one of your services".to_string()
            }
            // The name is model-supplied: bounded and escaped before it is echoed back.
            Self::Unknown { name } => {
                let shown: String = name.chars().take(64).collect();
                format!("Unknown service {shown:?}")
            }
        }
    }
}

fn unavailable(name: &str) -> ResolveError {
    ResolveError::Unavailable {
        name: name.to_string(),
    }
}

fn status_gate(row: &ServiceRow) -> Result<(), ResolveError> {
    match row.status {
        ServiceStatus::Active => Ok(()),
        ServiceStatus::Pending => Err(ResolveError::Pending {
            name: row.name.clone(),
        }),
        ServiceStatus::Rejected | ServiceStatus::Disabled | ServiceStatus::Deleting => {
            Err(unavailable(&row.name))
        }
    }
}

/// P8: the one place a per-user credential is gated on the turn's origin.
fn require_direct(origin: &TurnOrigin, name: &str) -> Result<(), ResolveError> {
    if !origin.direct {
        return Err(ResolveError::NeedsDirect {
            name: name.to_string(),
        });
    }
    Ok(())
}

/// Spec 5.6: a DISABLED (or deleted) user's per-user credentials are never minted.
async fn require_enabled_user(
    pool: &PgPool,
    principal: Uuid,
    name: &str,
) -> Result<(), ResolveError> {
    let active: Option<bool> = sqlx::query_scalar(
        r#"SELECT status = 'active' FROM "user" WHERE id = $1"#,
    )
    .bind(principal)
    .fetch_optional(pool)
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "resolving a service: reading the user's status failed");
        unavailable(name)
    })?;
    if active == Some(true) {
        Ok(())
    } else {
        Err(unavailable(name))
    }
}

/// The user's key for this service exists (P4: looked up under the TURN principal only).
async fn require_keyed(
    pool: &PgPool,
    principal: Uuid,
    row: &ServiceRow,
) -> Result<(), ResolveError> {
    match secret_meta::get_secret_meta(pool, Some(principal), &row.id.to_string()).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(ResolveError::NotKeyed {
            name: row.name.clone(),
        }),
        Err(e) => {
            tracing::error!(error = %e, "resolving a service: reading the key metadata failed");
            Err(unavailable(&row.name))
        }
    }
}

fn port_and_position(row: &ServiceRow) -> Option<(u16, ServicePosition)> {
    Some((
        u16::try_from(row.port).ok()?,
        serde_json::from_value(row.position.clone()).ok()?,
    ))
}

/// A descriptor over the USER's key: `owner = Some(principal)` and `Managed { key = service uuid }`, the shape the broker rebuilds
/// itself (spec 4.3 step 2). An operator `per_user` TEMPLATE (`row.owner_user_id == None`) sets `template: true` and needs no
/// boundary policy (the broker skips `host_patterns` for it, R-C); a user-owned service is minted only when the policy is present
/// and admits the host and port (the broker re-checks).
fn user_descriptor(
    ctx: &ServiceContext,
    principal: Uuid,
    row: &ServiceRow,
) -> Result<SvcDescriptor, ResolveError> {
    let template = match row.owner_user_id {
        None => true,
        // Only the turn principal's own service: owner == turn principal (P4).
        Some(owner) if owner == principal => false,
        Some(_) => return Err(unavailable(&row.name)),
    };
    let Some((port, position)) = port_and_position(row) else {
        return Err(unavailable(&row.name));
    };
    if !template {
        let Some(policy) = ctx.policy.as_deref() else {
            return Err(unavailable(&row.name));
        };
        if !policy.admits_host(&row.host) || !policy.admits_port(port) {
            return Err(unavailable(&row.name));
        }
    }
    Ok(SvcDescriptor {
        id: row.id,
        owner: Some(principal),
        host: row.host.clone(),
        port,
        path_prefix: row.path_prefix.clone(),
        position,
        secret: SvcSecret::Managed {
            key: row.id.to_string(),
        },
        template,
    })
}

/// A descriptor over a named SHARED secret (managed or external). `Ok(None)` = not usable (no key, malformed row); `Err` = the store failed.
pub(crate) async fn shared_descriptor(
    pool: &PgPool,
    row: &ServiceRow,
) -> anyhow::Result<Option<SvcDescriptor>> {
    let Some(key) = row.shared_secret.as_deref() else {
        return Ok(None);
    };
    let Some((port, position)) = port_and_position(row) else {
        return Ok(None);
    };
    let Some(meta) = secret_meta::get_secret_meta(pool, None, key)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
    else {
        return Ok(None);
    };
    let secret = match (meta.mode, meta.external_ref) {
        (SecretMode::Managed, _) => SvcSecret::Managed {
            key: key.to_string(),
        },
        (SecretMode::External, Some(r)) => SvcSecret::External { r#ref: r },
        (SecretMode::External, None) => return Ok(None),
    };
    Ok(Some(SvcDescriptor {
        id: row.id,
        owner: None,
        host: row.host.clone(),
        port,
        path_prefix: row.path_prefix.clone(),
        position,
        secret,
        template: false,
    }))
}

/// The per-user path shared by templates and own services: DIRECT, enabled user, keyed, then the descriptor.
async fn per_user(
    deps: &ResolveDeps<'_>,
    principal: Uuid,
    origin: &TurnOrigin,
    row: &ServiceRow,
) -> Result<SvcDescriptor, ResolveError> {
    if !matches!(row.scope, ServiceScope::PerUser) {
        return Err(unavailable(&row.name));
    }
    status_gate(row)?;
    require_direct(origin, &row.name)?;
    require_enabled_user(deps.pool, principal, &row.name).await?;
    require_keyed(deps.pool, principal, row).await?;
    user_descriptor(deps.ctx, principal, row)
}

/// A capability's declared `user_credentials` for ONE model-visible call (forgejo #118): every distinct name must be an
/// OPERATOR service (`owner_user_id IS NULL`) with scope `per_user`, then the same per-user path a tool Job takes (status
/// gate, DIRECT turn, enabled user, keyed, descriptor). A static catalog id, a shared service, a user-owned service and an
/// unknown name are all `Unavailable`: a capability reaches shared services through the G6b exchange, never here. Names are
/// resolved in the order given and the FIRST refusal wins for the whole call (no partial grant). Duplicates are skipped.
pub async fn resolve_capability_user_credentials(
    deps: &ResolveDeps<'_>,
    principal: Uuid,
    origin: &TurnOrigin,
    names: &[String],
) -> Result<Vec<(String, SvcDescriptor)>, ResolveError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for name in names {
        if !seen.insert(name.as_str()) {
            continue;
        }
        if deps.ctx.catalog.entries.iter().any(|e| &e.id == name) {
            tracing::warn!(service = %name, "capability user_credentials names a static catalog id; refused");
            return Err(unavailable(name));
        }
        let row = match service::find_service_by_name(deps.pool, None, name).await {
            Ok(Some(row)) => row,
            Ok(None) => {
                tracing::warn!(service = %name, "capability user_credentials names no operator service; refused");
                return Err(unavailable(name));
            }
            Err(e) => {
                tracing::error!(error = %e, "resolving a capability user credential failed");
                return Err(unavailable(name));
            }
        };
        if !matches!(row.scope, ServiceScope::PerUser) {
            tracing::warn!(service = %name, "capability user_credentials names a shared service; refused");
            return Err(unavailable(name));
        }
        out.push((name.clone(), per_user(deps, principal, origin, &row).await?));
    }
    Ok(out)
}

/// Resolves one manifest `credentials` entry. `Ok(None)` = a static catalog id, or an id that names no service (the runner's own catalog
/// check still decides a dangling one, exactly as before). An operator `shared` service becomes a descriptor in any turn; a `per_user`
/// template only in a DIRECT turn for an enabled user who keyed it (P8).
pub async fn resolve_named(
    deps: &ResolveDeps<'_>,
    principal: Uuid,
    origin: &TurnOrigin,
    id: &str,
) -> Result<Option<SvcDescriptor>, ResolveError> {
    if deps.ctx.catalog.entries.iter().any(|e| e.id == id) {
        return Ok(None);
    }
    let row = match service::find_service_by_name(deps.pool, None, id).await {
        Ok(Some(row)) => row,
        Ok(None) => return Ok(None),
        Err(e) => {
            tracing::error!(error = %e, "resolving a named service failed");
            return Err(unavailable(id));
        }
    };
    status_gate(&row)?;
    match row.scope {
        ServiceScope::Shared => match shared_descriptor(deps.pool, &row).await {
            Ok(Some(d)) => Ok(Some(d)),
            Ok(None) => Err(unavailable(id)),
            Err(e) => {
                tracing::error!(error = %e, "resolving a shared service failed");
                Err(unavailable(id))
            }
        },
        ServiceScope::PerUser => per_user(deps, principal, origin, &row).await.map(Some),
    }
}

/// `user_services` tools: resolves `name` among the caller's OWN services and the operator templates the tool does not already name
/// (`exclude_named`). Shared services are named by manifests, never chosen by argument; another user's service is invisible; a name
/// that is both an own service and a template is ambiguous and refused.
pub async fn resolve_user_service(
    deps: &ResolveDeps<'_>,
    principal: Uuid,
    origin: &TurnOrigin,
    name: &str,
    exclude_named: &[String],
) -> Result<SvcDescriptor, ResolveError> {
    let unknown = || ResolveError::Unknown {
        name: name.to_string(),
    };
    if !valid_service_name(name) || exclude_named.iter().any(|n| n == name) {
        return Err(unknown());
    }
    let lookup_failed = |e: &dyn std::fmt::Display| {
        tracing::error!(error = %e, "resolving a user service failed");
        unavailable(name)
    };
    let own = service::find_service_by_name(deps.pool, Some(principal), name)
        .await
        .map_err(|e| lookup_failed(&e))?;
    let operator = service::find_service_by_name(deps.pool, None, name)
        .await
        .map_err(|e| lookup_failed(&e))?;
    match (own, operator) {
        (Some(_), Some(_)) => Err(unavailable(name)),
        (Some(row), None) => per_user(deps, principal, origin, &row).await,
        (None, Some(row)) if matches!(row.scope, ServiceScope::PerUser) => {
            per_user(deps, principal, origin, &row).await
        }
        (None, _) => Err(unknown()),
    }
}

/// `KUBECLAW_SERVICE_<NAME>_URL`.
pub fn service_env_name(service_name: &str) -> String {
    format!(
        "KUBECLAW_SERVICE_{}_URL",
        service_name.to_ascii_uppercase().replace('-', "_")
    )
}

/// The env a `user_services` tool reads its one service from.
pub const USER_SERVICE_ENV: &str = "KUBECLAW_SERVICE_URL";

fn add(
    grant: &mut ServiceGrant,
    ctx: &ServiceContext,
    name: &str,
    env: String,
    descriptor: SvcDescriptor,
    named_in_manifest: bool,
) -> Result<(), ResolveError> {
    let url = ctx
        .service_url(descriptor.id)
        .ok_or_else(|| unavailable(name))?;
    if descriptor.owner.is_some() {
        grant.per_user_names.push(name.to_string());
    }
    if named_in_manifest {
        grant.service_ids.push(name.to_string());
    }
    grant.envs.insert(env, url);
    // The broker token refuses a duplicate descriptor id: a user_services pick that is also named in the manifest is excluded by
    // `exclude_named`, so a duplicate here would be a logic error; refuse rather than mint a token the mint step will reject.
    if grant.descriptors.iter().any(|d| d.id == descriptor.id) {
        return Err(unavailable(name));
    }
    grant.descriptors.push(descriptor);
    Ok(())
}

/// Everything one tool dispatch needs: the manifest's `credentials` that name services (deduplicated; static ids pass through
/// untouched) and, for a `user_services` tool, the one service its `service` argument picks. Fails the whole dispatch on the first
/// refusal -- no Job is created for a half-granted tool.
pub async fn resolve_tool_grant(
    deps: &ResolveDeps<'_>,
    principal: Uuid,
    origin: &TurnOrigin,
    credentials: &[String],
    user_services: bool,
    arguments: &serde_json::Value,
) -> Result<ServiceGrant, ResolveError> {
    let mut grant = ServiceGrant::default();
    let mut seen = BTreeSet::new();
    for id in credentials {
        if !seen.insert(id.as_str()) {
            continue;
        }
        if let Some(descriptor) = resolve_named(deps, principal, origin, id).await? {
            add(
                &mut grant,
                deps.ctx,
                id,
                service_env_name(id),
                descriptor,
                true,
            )?;
        }
    }
    if user_services {
        let name = arguments
            .get("service")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let named = grant.service_ids.clone();
        let descriptor = resolve_user_service(deps, principal, origin, name, &named).await?;
        add(
            &mut grant,
            deps.ctx,
            name,
            USER_SERVICE_ENV.to_string(),
            descriptor,
            false,
        )?;
    }
    if grant.descriptors.len() > MAX_SVC_DESCRIPTORS {
        return Err(unavailable("services"));
    }
    Ok(grant)
}

/// The JSON part of a tool-result text block: the whole (trimmed) text when it is one JSON object, or the remainder after exactly
/// the reference tools' prefix `upstream returned <3-digit status>[ <reason phrase>]: `. Anything else is `None`; no searching.
fn json_body(text: &str) -> Option<&str> {
    let t = text.trim();
    if t.starts_with('{') {
        return Some(t);
    }
    let rest = t.strip_prefix("upstream returned ")?;
    let digits = rest.get(..3)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let rest = &rest[3..];
    let body = match rest.strip_prefix(": ") {
        Some(b) => b,
        None => {
            let (phrase, b) = rest.strip_prefix(' ')?.split_once(": ")?;
            if phrase.is_empty()
                || !phrase
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-' || c == '\'')
            {
                return None;
            }
            b
        }
    };
    body.starts_with('{').then_some(body)
}

/// The broker refusal code (`secret_missing` or `binding_mismatch`) that a tool ERROR result carries in a text block that is
/// the broker's JSON body `{"error","code"}` (R-D); incidental mentions of the words in tool or upstream output never count.
pub fn broker_refusal_code(content: &serde_json::Value) -> Option<String> {
    if content.get("isError").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    content
        .get("content")
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
        .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
        .filter_map(|t| serde_json::from_str::<serde_json::Value>(json_body(t)?).ok())
        .filter_map(|v| {
            v.as_object()
                .and_then(|o| o.get("code"))
                .and_then(|c| c.as_str().map(str::to_string))
        })
        .find(|c| c == "secret_missing" || c == "binding_mismatch")
}

/// Spec 5.1: the broker codes `secret_missing` / `binding_mismatch` reach the model as "your key for <name> is missing / no longer
/// matches -- send it again with `/secret <name>`". The broker answers these as JSON `{"error","code"}` (R-D); the code is matched in
/// the result text. Applied to a FOREGROUND tool result only when the dispatch carried per-user services; the original blocks are
/// kept and one hint block is appended.
pub fn map_broker_codes(mut content: serde_json::Value, grant: &ServiceGrant) -> serde_json::Value {
    if grant.per_user_names.is_empty() {
        return content;
    }
    let Some(code) = broker_refusal_code(&content) else {
        return content;
    };
    let missing = code == "secret_missing";
    let who = grant.per_user_names.join(", ");
    let command = match grant.per_user_names.as_slice() {
        [only] => format!("/secret {only}"),
        _ => "/secret <name>".to_string(),
    };
    let what = if missing {
        "is missing"
    } else {
        "no longer matches"
    };
    let hint = format!("Your key for {who} {what} \u{2014} send it again with `{command}`.");
    if let Some(blocks) = content.get_mut("content").and_then(|c| c.as_array_mut()) {
        blocks.push(serde_json::json!({"type": "text", "text": hint}));
    }
    content
}

/// How an id the static catalog does not know looks to a G6b capability exchange.
#[derive(Debug, Clone, PartialEq)]
pub enum SharedLookup {
    /// No operator service has this name.
    NotAService,
    /// A service exists but a capability cannot use it: a per-user template (no user principal), not `active`, or no usable key.
    NotUsable,
    Usable(SvcDescriptor),
}

/// `Err` = the store failed (the exchange fails closed, 503); never mapped onto `NotAService` or `NotUsable`.
pub async fn shared_service_for_capability(
    pool: &PgPool,
    name: &str,
) -> anyhow::Result<SharedLookup> {
    let Some(row) = service::find_service_by_name(pool, None, name)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
    else {
        return Ok(SharedLookup::NotAService);
    };
    if !matches!(row.scope, ServiceScope::Shared) || !matches!(row.status, ServiceStatus::Active) {
        return Ok(SharedLookup::NotUsable);
    }
    Ok(match shared_descriptor(pool, &row).await? {
        Some(d) => SharedLookup::Usable(d),
        None => SharedLookup::NotUsable,
    })
}

#[cfg(test)]
mod broker_refusal_tests {
    use super::*;

    #[test]
    fn broker_refusal_code_reads_only_a_tool_error_whose_text_is_the_brokers_json_body() {
        let body = |code: &str| serde_json::json!({"content": [{"type": "text", "text": format!("upstream returned 403: {{\"error\":\"x\",\"code\":\"{code}\"}}")}], "isError": true});
        assert_eq!(broker_refusal_code(&body("secret_missing")).as_deref(), Some("secret_missing"));
        assert_eq!(broker_refusal_code(&body("binding_mismatch")).as_deref(), Some("binding_mismatch"));
        assert_eq!(broker_refusal_code(&body("other")), None);
        let bare = serde_json::json!({"content": [{"type": "text", "text": "{\"error\":\"x\",\"code\":\"secret_missing\"}"}], "isError": true});
        assert_eq!(broker_refusal_code(&bare).as_deref(), Some("secret_missing"), "a bare JSON body counts");
        let ok = serde_json::json!({"content": [{"type": "text", "text": "{\"code\":\"secret_missing\"}"}], "isError": false});
        assert_eq!(broker_refusal_code(&ok), None, "not an error result");
        let prose = serde_json::json!({"content": [{"type": "text", "text": "the words secret_missing appear here"}], "isError": true});
        assert_eq!(broker_refusal_code(&prose), None, "an incidental mention never counts");
    }
}
