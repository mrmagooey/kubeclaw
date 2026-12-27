//! `kubeclaw/services_list`, `kubeclaw/service_add`, `kubeclaw/service_remove` (secret backends spec 5.4).
//!
//! Offered only in DIRECT turns of a real (non-anonymous) user (`BuiltinTool::offered_in`) and re-checked on every call. They
//! never take or return a key: `service_add` registers a destination and tells the model the USER must send `/secret <name>`.
//! Replies are fixed text; nothing the model typed is echoed except the name, which `valid_service_name` has already restricted.

use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use kubeclaw_broker::service_policy::ServicePolicy;
use kubeclaw_broker::token::ServicePosition;
use kubeclaw_broker::Catalog;
use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, Verb};
use kubeclaw_store::audit::insert_identity_audit;
use kubeclaw_store::secret_meta;
use kubeclaw_store::service::{
    self, NewService, ServiceRow, ServiceScope, ServiceStatus, StoreError,
};
use kubeclaw_store::ChannelInstanceId;
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::chat::{channel_may_set_keys, user_is_enabled_human, CHANNEL_REFUSAL};
use super::lifecycle::{self, LifecycleDeps, LifecycleError};
use super::names::{self, NameRefusal};
use super::service_spec::{self, valid_service_name, ServiceTarget};
use super::writer::{SecretWriteError, SecretWriter};
use super::BackendKind;
use crate::turn::tools::{BuiltinTool, CallMeta};
use crate::turn::TurnContext;
use crate::turn::tools::{user_bail, user_err};

pub const SERVICES_LIST_TOOL: &str = "kubeclaw/services_list";
pub const SERVICE_ADD_TOOL: &str = "kubeclaw/service_add";
pub const SERVICE_REMOVE_TOOL: &str = "kubeclaw/service_remove";

/// The `file` backend is read-only: a managed key can never be stored, so a service that needs one is refused up front.
pub const CANNOT_STORE_KEYS: &str = "this deployment cannot store keys";
const NEEDS_DIRECT: &str = "This is only available in a direct conversation with the user.";
const NOT_PERMITTED: &str = "not permitted";
const POLICY_ABSENT: &str = "Adding services is not enabled on this installation.";
const BAD_ARGS: &str = "invalid arguments: expected {name, url, auth}";
const BAD_NAME: &str =
    "Invalid service name: use lower-case letters, digits and hyphens (at most 63).";
const NAME_TAKEN: &str = "That service name is not available.";
const TOO_MANY: &str = "You have reached the maximum number of services.";
const URL_HOST_NOT_ADMITTED: &str =
    "That host is not allowed by this installation's service policy.";
const URL_PORT: &str = "That port is not allowed by this installation's service policy.";
const NO_SUCH: &str = "no such service";
const TEMP_UNAVAILABLE: &str = "The service tools are temporarily unavailable; try again later.";

/// Internal failures (database, policy engine) reach the model as one fixed sentence; the detail goes to the log only.
trait Fixed<T> {
    fn fixed(self, what: &'static str) -> anyhow::Result<T>;
}
impl<T, E: std::fmt::Display> Fixed<T> for Result<T, E> {
    fn fixed(self, what: &'static str) -> anyhow::Result<T> {
        self.map_err(|e| {
            tracing::error!(error = %e, what, "service tool failed");
            user_err!(TEMP_UNAVAILABLE)
        })
    }
}

/// Test seam: runs between the cap check and the insert of `service_add`, so a test can place a competing row exactly there.
#[doc(hidden)]
pub type BeforeInsertHook = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// Spec 5.4: the destination of a user-created service. The shape rules are `service_spec::parse_service_url` (shared with the
/// operator route); the installation's boundary policy (`host_patterns`, `ports`) is applied on top, which operator services skip.
pub fn parse_user_service_url(
    raw: &str,
    policy: &ServicePolicy,
) -> Result<ServiceTarget, &'static str> {
    let t = service_spec::parse_service_url(raw)?;
    if !policy.admits_port(t.port) {
        return Err(URL_PORT);
    }
    if !policy.admits_host(&t.host) {
        return Err(URL_HOST_NOT_ADMITTED);
    }
    Ok(t)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddMode {
    /// `services:create_own` (mode C): the service is `active` at once.
    Create,
    /// `services:propose` (mode B): the service is `pending` until an admin approves it.
    Propose,
}

impl AddMode {
    pub fn status_text(self) -> &'static str {
        match self {
            AddMode::Create => "active",
            AddMode::Propose => "pending",
        }
    }
    fn status(self) -> ServiceStatus {
        match self {
            AddMode::Create => ServiceStatus::Active,
            AddMode::Propose => ServiceStatus::Pending,
        }
    }
}

/// The mode a caller gets from its grants. Without the boundary policy every mode is `None`, grants or not.
pub fn mode_for(has_create_own: bool, has_propose: bool, policy_present: bool) -> Option<AddMode> {
    if !policy_present {
        return None;
    }
    if has_create_own {
        Some(AddMode::Create)
    } else if has_propose {
        Some(AddMode::Propose)
    } else {
        None
    }
}

/// The one place the tools read "this turn's originating Inbound was DIRECT" (Task 8 carries it on the turn context).
fn turn_is_direct(ctx: &TurnContext) -> bool {
    ctx.origin.direct
}

/// Offered to the model only in a DIRECT turn of a real user; the anonymous principal never sees them.
fn offered(ctx: &TurnContext) -> bool {
    turn_is_direct(ctx) && ctx.principal.0 != kubeclaw_store::ANONYMOUS_PRINCIPAL
}

#[derive(Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    /// Backend key(s) and row are gone.
    Removed,
    /// A backend failure left the row `deleting`; the reaper finishes it.
    Deferred,
}

#[async_trait]
pub trait ServiceDeleter: Send + Sync {
    async fn delete_service(&self, id: Uuid) -> anyhow::Result<DeleteOutcome>;
}

/// Production deleter: `lifecycle::delete_service` (backend key first, then the row). A backend or post-mark store failure leaves the
/// row `deleting` for the reaper, which is a deferral; a failure before the row was marked changed nothing and is a real error.
pub struct LifecycleDeleter {
    deps: LifecycleDeps,
}

impl LifecycleDeleter {
    pub fn new(deps: LifecycleDeps) -> Self {
        LifecycleDeleter { deps }
    }
}

#[async_trait]
impl ServiceDeleter for LifecycleDeleter {
    async fn delete_service(&self, id: Uuid) -> anyhow::Result<DeleteOutcome> {
        match lifecycle::delete_service(&self.deps, id).await {
            Ok(()) | Err(LifecycleError::NotFound) => Ok(DeleteOutcome::Removed),
            Err(LifecycleError::Backend(_)) | Err(LifecycleError::Incomplete(_)) => {
                Ok(DeleteOutcome::Deferred)
            }
            Err(LifecycleError::Store(m)) => {
                tracing::error!(error = %m, service = %id, "deleting a service failed before it was marked");
                user_bail!("deleting the service failed")
            }
        }
    }
}

/// Shared by the three tools.
pub struct UserServicesCtx {
    pool: PgPool,
    policy: Arc<dyn PolicyEngine + Send + Sync>,
    /// `None` = the boundary policy file is absent: nobody can add.
    service_policy: Option<Arc<ServicePolicy>>,
    catalog: Arc<Catalog>,
    writer: Arc<dyn SecretWriter>,
    deleter: Arc<dyn ServiceDeleter>,
    backend: BackendKind,
    before_insert: Option<BeforeInsertHook>,
}

impl UserServicesCtx {
    pub fn new(
        pool: PgPool,
        policy: Arc<dyn PolicyEngine + Send + Sync>,
        service_policy: Option<Arc<ServicePolicy>>,
        catalog: Arc<Catalog>,
        writer: Arc<dyn SecretWriter>,
        deleter: Arc<dyn ServiceDeleter>,
        backend: BackendKind,
    ) -> Self {
        UserServicesCtx {
            pool,
            policy,
            service_policy,
            catalog,
            writer,
            deleter,
            backend,
            before_insert: None,
        }
    }

    #[doc(hidden)]
    pub fn with_before_insert_hook(mut self, hook: BeforeInsertHook) -> Self {
        self.before_insert = Some(hook);
        self
    }

    async fn holds(&self, ctx: &TurnContext, grant: &str) -> anyhow::Result<bool> {
        let d = self
            .policy
            .authorize(&AuthzRequest {
                principal: ctx.principal,
                verb: Verb::Invoke,
                resource: ResourceRef(grant.to_string()),
                channel: Some(ChannelInstanceId(ctx.channel_instance.clone())),
                via: None,
                rationale: None,
                agent_run: None,
            })
            .await
            .fixed("authorizing a service grant")?;
        Ok(matches!(d, Decision::Allow))
    }

    async fn audit(&self, ctx: &TurnContext, verdict: &str, resource: &str, reason: &str) {
        let via = format!("channel:{}", ctx.channel_instance);
        if let Err(e) = insert_identity_audit(
            &self.pool,
            Some(ctx.principal.0),
            resource,
            verdict,
            reason,
            Some(&via),
        )
        .await
        {
            tracing::error!(error = %e, "writing a service-tool audit row failed");
        }
    }

    /// DIRECT and an enabled human; every tool starts here.
    async fn gate(&self, ctx: &TurnContext) -> anyhow::Result<()> {
        if !turn_is_direct(ctx) {
            user_bail!(NEEDS_DIRECT);
        }
        if !user_is_enabled_human(&self.pool, ctx.principal.0)
            .await
            .fixed("checking the user")?
        {
            user_bail!(NOT_PERMITTED);
        }
        Ok(())
    }

    /// The gate for the tools that change a user's services or keys. On a weakly authenticated channel (`none` or
    /// `adapter_attested`) the sender's identity is only what the adapter asserts, so the same rule as `/secret` applies: the
    /// instance's capped ceiling must hold `invoke secret:user`. A failed read of either fact refuses (fail closed).
    async fn gate_mutation(&self, ctx: &TurnContext, resource: &str) -> anyhow::Result<()> {
        self.gate(ctx).await?;
        let weak = kubeclaw_store::channel_verification(&self.pool, &ctx.channel_instance)
            .await
            .fixed("reading the channel scheme")?;
        let weak = matches!(
            weak,
            kubeclaw_store::Verification::None | kubeclaw_store::Verification::AdapterAttested
        );
        let allowed = channel_may_set_keys(self.policy.as_ref(), &ctx.channel_instance, weak)
            .await
            .fixed("reading the channel ceiling")?;
        if !allowed {
            self.audit(ctx, "deny", resource, "refused;reason=channel_not_verified")
                .await;
            user_bail!(CHANNEL_REFUSAL);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- services_list

pub struct ServicesListBuiltin(Arc<UserServicesCtx>);
impl ServicesListBuiltin {
    pub fn new(c: Arc<UserServicesCtx>) -> Self {
        ServicesListBuiltin(c)
    }
}

#[async_trait]
impl BuiltinTool for ServicesListBuiltin {
    fn name(&self) -> &'static str {
        SERVICES_LIST_TOOL
    }
    fn description(&self) -> &'static str {
        "List the services this user can use with their own key: the services they added and the administrator's per-user templates. \
Each entry has name, kind (own|template), host, port, path_prefix, status, keyed (whether the user has stored a key) and version. \
To store or replace a key the USER sends `/secret <name>` themselves in this direct chat; never ask them to paste a key to you."
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    fn offered_in(&self, ctx: &TurnContext) -> bool {
        offered(ctx)
    }
    async fn call(
        &self,
        ctx: &TurnContext,
        _arguments: serde_json::Value,
        _meta: CallMeta,
    ) -> anyhow::Result<serde_json::Value> {
        let c = &self.0;
        c.gate(ctx).await?;
        let user = ctx.principal.0;
        let own = service::list_services(&c.pool, Some(Some(user)), None)
            .await
            .fixed("listing own services")?;
        let templates: Vec<ServiceRow> = service::list_services(&c.pool, Some(None), None)
            .await
            .fixed("listing templates")?
            .into_iter()
            .filter(|r| {
                matches!(r.scope, ServiceScope::PerUser)
                    && matches!(r.status, ServiceStatus::Active)
            })
            .collect();
        let mut out = Vec::new();
        for (kind, rows) in [("own", own), ("template", templates)] {
            for r in rows {
                let meta = secret_meta::get_secret_meta(&c.pool, Some(user), &r.id.to_string())
                    .await
                    .fixed("reading key metadata")?;
                out.push(serde_json::json!({
                    "name": r.name,
                    "kind": kind,
                    "host": r.host,
                    "port": r.port,
                    "path_prefix": r.path_prefix,
                    "status": service_spec::status_str(r.status),
                    "keyed": meta.is_some(),
                    "version": meta.map(|m| m.version),
                }));
            }
        }
        Ok(serde_json::json!({
            "services": out,
            "note": "To add or replace a key, the user sends `/secret <name>` themselves in this direct chat."
        }))
    }
}

// ---------------------------------------------------------------- service_add

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddArgs {
    name: String,
    url: String,
    auth: String,
}

pub struct ServiceAddBuiltin(Arc<UserServicesCtx>);
impl ServiceAddBuiltin {
    pub fn new(c: Arc<UserServicesCtx>) -> Self {
        ServiceAddBuiltin(c)
    }
}

fn build_new_service(
    user: Uuid,
    ctx: &TurnContext,
    name: &str,
    target: &ServiceTarget,
    position: &ServicePosition,
    mode: AddMode,
) -> anyhow::Result<NewService> {
    Ok(NewService {
        name: name.to_string(),
        owner_user_id: Some(user),
        scope: ServiceScope::PerUser,
        host: target.host.clone(),
        port: i32::from(target.port),
        path_prefix: target.path_prefix.clone(),
        position: serde_json::to_value(position)?,
        shared_secret: None,
        status: mode.status(),
        origin_instance: Some(ctx.channel_instance.clone()),
        origin_conversation: Some(ctx.conversation_ref.clone()),
        created_by: format!("user:{user}"),
    })
}

#[async_trait]
impl BuiltinTool for ServiceAddBuiltin {
    fn name(&self) -> &'static str {
        SERVICE_ADD_TOOL
    }
    fn description(&self) -> &'static str {
        "Register a new HTTPS service the user wants to call with THEIR OWN key. Arguments: name (lower-case letters, digits, hyphens), \
url (https://host[:port][/path], no query), auth (bearer | header:<Name> | basic:<username> | body:<field> | query:<param> | json:<field>). The service may start \
pending administrator approval. This tool never takes the key: afterwards tell the user to first send `/secret <name>` themselves in \
this direct chat to see where the key would go, then send it; never ask them to paste the key to you."
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "required": ["name", "url", "auth"],
            "additionalProperties": false,
            "properties": {
                "name": {"type": "string"},
                "url": {"type": "string", "description": "https://host[:port][/path]"},
                "auth": {"type": "string", "description": "bearer | header:<Name> | basic:<username> | body:<field> | query:<param> | json:<field>"}
            }
        })
    }
    fn offered_in(&self, ctx: &TurnContext) -> bool {
        offered(ctx)
    }
    async fn call(
        &self,
        ctx: &TurnContext,
        arguments: serde_json::Value,
        _meta: CallMeta,
    ) -> anyhow::Result<serde_json::Value> {
        let c = &self.0;
        c.gate_mutation(ctx, "service:add").await?;
        let args: AddArgs =
            serde_json::from_value(arguments).map_err(|_| user_err!(BAD_ARGS))?;
        let user = ctx.principal.0;
        // No boundary policy, no user-created services, whatever the grants say.
        let Some(sp) = c.service_policy.as_deref() else {
            c.audit(ctx, "deny", "service:add", "refused;reason=policy_absent")
                .await;
            user_bail!(POLICY_ABSENT);
        };
        // The key for a user service can only live in a writable backend; on `file` it could never be stored.
        if c.backend == BackendKind::File {
            c.audit(
                ctx,
                "deny",
                "service:add",
                "refused;reason=backend_read_only",
            )
            .await;
            user_bail!(CANNOT_STORE_KEYS);
        }
        let create = c.holds(ctx, "services:create_own").await?;
        let propose = if create {
            false
        } else {
            c.holds(ctx, "services:propose").await?
        };
        let Some(mode) = mode_for(create, propose, true) else {
            c.audit(ctx, "deny", "service:add", "refused;reason=no_mode_grant")
                .await;
            user_bail!(NOT_PERMITTED);
        };
        match names::user_name_refusal(&c.pool, &c.catalog, user, &args.name)
            .await
            .fixed("checking the service name")?
        {
            None => {}
            Some(NameRefusal::Invalid) => user_bail!(BAD_NAME),
            Some(_) => user_bail!(NAME_TAKEN),
        }
        let target = parse_user_service_url(&args.url, sp).map_err(|m| user_err!(m))?;
        let position = service_spec::parse_auth(&args.auth).map_err(|m| user_err!(m))?;
        let max = i64::from(sp.max_services_per_user);
        if service::count_user_services(&c.pool, user)
            .await
            .fixed("counting services")?
            >= max
        {
            user_bail!(TOO_MANY);
        }
        let new = build_new_service(user, ctx, &args.name, &target, &position, mode)
            .fixed("building the service")?;
        if let Some(hook) = &c.before_insert {
            hook().await;
        }
        let row = match service::insert_service(&c.pool, &new).await {
            Ok(r) => r,
            // Unique (owner, name) or the operator/user exclusion trigger (migration 0035): the same friendly refusal.
            Err(StoreError::Conflict) => user_bail!(NAME_TAKEN),
            Err(StoreError::UnknownOwner) => user_bail!(NOT_PERMITTED),
            Err(e) => {
                tracing::error!(error = %e, "creating a user service failed");
                user_bail!("creating the service failed");
            }
        };
        // Concurrent adds could both pass the count above. Re-count after the insert; over the cap, remove THIS call's own row only
        // (it has no key yet, so there is nothing in the backend to clean up). Two true races can both see the other's row and
        // both back out, over-refusing; that errs on the side of the cap and the user simply retries. If the removal itself fails the
        // row stays over the cap until the user removes a service: log it and answer with fixed text, never an internal error.
        if service::count_user_services(&c.pool, user)
            .await
            .fixed("re-counting services")?
            > max
        {
            if let Err(e) = service::delete_service_row(&c.pool, row.id).await {
                tracing::error!(error = %e, service = %row.id, "removing a service that exceeded the per-user maximum failed");
                user_bail!(TEMP_UNAVAILABLE);
            }
            user_bail!(TOO_MANY);
        }
        c.audit(
            ctx,
            "allow",
            &format!("service:{}", row.id),
            &format!("created;mode={};host={}", mode.status_text(), target.host),
        )
        .await;
        Ok(serde_json::json!({
            "id": row.id.to_string(),
            "name": args.name,
            "host": target.host,
            "port": target.port,
            "path_prefix": target.path_prefix,
            "status": mode.status_text(),
            "next_step": format!(
                "Tell the user to send `/secret {0}` themselves in this direct chat: the first send shows where the key would go, and \
        sending it again with the key stores it. Never ask them to paste the key to you.{1}",
                args.name,
                if matches!(mode, AddMode::Propose) {
                    " The service is pending administrator approval; they will be told the outcome."
                } else {
                    ""
                }
            ),
        }))
    }
}

// ---------------------------------------------------------------- service_remove

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveArgs {
    name: String,
}

pub struct ServiceRemoveBuiltin(Arc<UserServicesCtx>);
impl ServiceRemoveBuiltin {
    pub fn new(c: Arc<UserServicesCtx>) -> Self {
        ServiceRemoveBuiltin(c)
    }
}

#[async_trait]
impl BuiltinTool for ServiceRemoveBuiltin {
    fn name(&self) -> &'static str {
        SERVICE_REMOVE_TOOL
    }
    fn description(&self) -> &'static str {
        "Remove one of the user's own services (and its stored key), or, for an administrator's per-user template, remove only the \
user's stored key for it. Argument: name."
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "required": ["name"],
            "additionalProperties": false,
            "properties": {"name": {"type": "string"}}
        })
    }
    fn offered_in(&self, ctx: &TurnContext) -> bool {
        offered(ctx)
    }
    async fn call(
        &self,
        ctx: &TurnContext,
        arguments: serde_json::Value,
        _meta: CallMeta,
    ) -> anyhow::Result<serde_json::Value> {
        let c = &self.0;
        c.gate_mutation(ctx, "service:remove").await?;
        let args: RemoveArgs = serde_json::from_value(arguments)
            .map_err(|_| user_err!("invalid arguments: expected {{name}}"))?;
        if !valid_service_name(&args.name) {
            user_bail!(BAD_NAME);
        }
        let user = ctx.principal.0;
        // Own service first.
        if let Some(own) = service::find_service_by_name(&c.pool, Some(user), &args.name)
            .await
            .fixed("looking up the service")?
        {
            if own.owner_user_id != Some(user) {
                user_bail!(NO_SUCH);
            }
            let outcome = c
                .deleter
                .delete_service(own.id)
                .await
                .fixed("deleting the service")?;
            c.audit(
                ctx,
                "allow",
                &format!("service:{}", own.id),
                "removed;kind=own",
            )
            .await;
            return Ok(match outcome {
                DeleteOutcome::Removed => serde_json::json!({"removed": true, "name": args.name}),
                DeleteOutcome::Deferred => serde_json::json!({
                    "removed": false, "status": "deleting", "name": args.name,
                    "note": "The service is being deleted; the backend was unreachable, so deletion completes automatically."
                }),
            });
        }
        // An operator per-user template: only the caller's key.
        if let Some(t) = service::find_service_by_name(&c.pool, None, &args.name)
            .await
            .fixed("looking up the template")?
        {
            if t.owner_user_id.is_none() && matches!(t.scope, ServiceScope::PerUser) {
                let key = t.id.to_string();
                if secret_meta::get_secret_meta(&c.pool, Some(user), &key)
                    .await
                    .fixed("reading key metadata")?
                    .is_none()
                {
                    return Ok(serde_json::json!({
                        "removed": false, "name": args.name, "note": "You had no key stored for this service."
                    }));
                }
                // Backend first; the metadata row goes only after the backend delete succeeded (spec 5.6).
                // `ReadOnlyBackend` (file backend) means nothing can be stored there: nothing to delete, carry on.
                match c.writer.delete(Some(user), &key).await {
                    Ok(()) | Err(SecretWriteError::ReadOnlyBackend) => {}
                    Err(_) => user_bail!("removing the key failed; try again later"),
                }
                secret_meta::delete_secret_meta(&c.pool, Some(user), &key)
                    .await
                    .fixed("removing key metadata")?;
                c.audit(
                    ctx,
                    "allow",
                    &format!("service:{}", t.id),
                    "removed;kind=template_key",
                )
                .await;
                return Ok(serde_json::json!({
                    "removed": true, "name": args.name, "note": "Your key for this template was removed."
                }));
            }
        }
        user_bail!(NO_SUCH)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(patterns: &[&str]) -> ServicePolicy {
        serde_json::from_value(serde_json::json!({
            "host_patterns": patterns,
            "ports": [443, 8443],
            "max_services_per_user": 3
        }))
        .unwrap()
    }

    #[test]
    fn the_boundary_policy_decides_host_and_port() {
        let p = policy(&["*.acme.test", "exact.example.org"]);
        assert!(parse_user_service_url("https://api.acme.test", &p).is_ok());
        assert!(parse_user_service_url("https://exact.example.org", &p).is_ok());
        assert!(
            parse_user_service_url("https://acme.test", &p).is_err(),
            "a left-edge * needs at least one label"
        );
        assert!(parse_user_service_url("https://api.evil.test", &p).is_err());
        assert!(parse_user_service_url("https://sub.exact.example.org", &p).is_err());
        assert!(
            parse_user_service_url("https://api.acme.test:9000", &p).is_err(),
            "port not in policy"
        );
        assert!(parse_user_service_url("https://api.acme.test:8443", &p).is_ok());
        // Even a `*` policy cannot admit what the shared shape rules refuse.
        let any = policy(&["*"]);
        for bad in [
            "http://api.acme.test",
            "https://10.0.0.5",
            "https://127.1",
            "https://localhost",
            "https://user@api.acme.test",
            " https://api.acme.test",
            "https://api.acme.test/a\tb",
        ] {
            assert!(parse_user_service_url(bad, &any).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn p10_mode_requires_the_policy_and_a_grant() {
        assert_eq!(
            mode_for(true, true, true),
            Some(AddMode::Create),
            "create_own wins over propose"
        );
        assert_eq!(mode_for(true, false, true), Some(AddMode::Create));
        assert_eq!(mode_for(false, true, true), Some(AddMode::Propose));
        assert_eq!(mode_for(false, false, true), None, "mode A: no grant");
        // Grants without a policy are worth nothing.
        assert_eq!(mode_for(true, true, false), None);
        assert_eq!(mode_for(true, false, false), None);
        assert_eq!(mode_for(false, true, false), None);
        assert_eq!(AddMode::Create.status_text(), "active");
        assert_eq!(AddMode::Propose.status_text(), "pending");
    }
}
