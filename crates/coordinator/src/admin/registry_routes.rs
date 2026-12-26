//! `PUT|GET|DELETE /admin/registry/{tools,capabilities,channels}/:name` and
//! `GET /admin/registry/{tools,capabilities,channels}` (spec R1/R9). Each
//! handler: schema validation then semantic checks (R3), write via
//! `kubeclaw_store::registry`, a structured log line (R8/R2). Authentication
//! and the per-kind grant check (R5) are the route's `Access::Grant` entry in
//! the admin access table (`admin::access`), enforced by the middleware before
//! the handler runs; the handler only makes the second checks that depend on the
//! manifest (the mandatory-scope `admin:roles` check, the volume-class check).

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_proto::{validate, validate_args_json_schema, SchemaKind};
use kubeclaw_store::capability_health::HealthRow;
use kubeclaw_store::registry::{
    self, CapabilityManifest, ChannelManifest, ChannelPutOutcome, PutOutcome, ToolManifest,
};
use kubeclaw_store::PrincipalId;

use crate::capability::health::HealthView;

use super::error::AdminError;
use super::manifest_error::{invalid_manifest, name_mismatch, schema_error};
use super::strict::{AdminPath, NoParams, PageParams, StrictJson, StrictPage, StrictQuery};
use super::escalation;
use super::pagination::{Page};
use super::validation;
use super::access::Authed;
use super::{require_admin_grant, AdminState};
use kubeclaw_policy::Verb;

/// The grant that guards `POST|DELETE /admin/bindings` (`admin:roles`, as `binding_routes` guards it): whoever may bind a guard to every principal is who may
/// make a guard apply to every principal (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.2). No new admin resource.
const GRANT_ROLES: &str = "admin:roles";

/// `admin admin:roles` for a request that sets, keeps, changes or removes a capability's mandatory (`scope: "all"`) guard hook. A
/// missing grant is the 403 `escalation_refused` (and the escalation log line, `action` names which write path); an infrastructure
/// failure stays what `require_admin_grant` made of it.
async fn require_roles_for_mandatory_scope(
    state: &AdminState,
    actor: PrincipalId,
    name: &str,
    action: &'static str,
) -> Result<(), AdminError> {
    match require_admin_grant(state.policy.as_ref(), actor, GRANT_ROLES, Verb::Admin).await {
        Ok(()) => Ok(()),
        Err(e) if e.status == StatusCode::FORBIDDEN => {
            let missing = escalation::NotDominated { missing_grant: "admin admin:roles".to_string() };
            escalation::log_refusal(&state.pool, actor, "capability", name, action, &missing).await;
            let mut err = AdminError::forbidden_because(
                "escalation_refused",
                "changing a capability with a mandatory (scope all) guard hook requires the `admin admin:roles` permission",
            );
            err.required_permission = Some(GRANT_ROLES.to_string());
            err.required_verb = Some("admin".to_string());
            Err(err)
        }
        Err(e) => Err(e),
    }
}

/// One `info` line per hook this PUT newly makes mandatory, in the style of `log_on_tool_call_widening`.
fn log_mandatory_scope_set(principal: &PrincipalId, old: Option<&CapabilityManifest>, new: &CapabilityManifest) {
    let before = old.map(|m| (m.hooks.as_slice(), &m.hook_config));
    for hook in validation::newly_mandatory_hooks(before, &new.hooks, &new.hook_config) {
        tracing::info!(
            admin = %principal.0, kind = "capability", name = %new.name, hook = hook.dotted(),
            "admin registry hook scope all set"
        );
    }
}

/// A PUT answers with the stored resource (the same body a GET returns); spec §4.6 `warnings` ride along as an extra field, omitted
/// when there are none: a registry manifest is a document echoed as published (the PUT answers what the GET answers).
fn put_response<T: serde::Serialize>(
    status: StatusCode,
    resource: &T,
    warnings: Vec<String>,
) -> Result<Response, AdminError> {
    let mut body = serde_json::to_value(resource).map_err(|_| AdminError::internal())?;
    if let (false, Some(obj)) = (warnings.is_empty(), body.as_object_mut()) {
        obj.insert("warnings".to_string(), serde_json::json!(warnings));
    }
    Ok((status, Json(body)).into_response())
}

/// Spec §4.6: one `info` audit line when the new declaration is wider than the old.
fn log_identity_claims_widening(
    principal: &PrincipalId,
    kind: &str,
    name: &str,
    old: Option<&kubeclaw_store::registry::IdentityClaimsDecl>,
    new: Option<&kubeclaw_store::registry::IdentityClaimsDecl>,
) {
    let added = validation::widened_identity_claims(old, new);
    if !added.is_empty() {
        tracing::info!(
            admin = %principal.0, kind, name = %name, added_claims = ?added,
            "admin registry identity_claims widened"
        );
    }
}

/// Spec §4.4: one `info` audit line per turn hook a PUT newly turns `include_text` on for (the capability starts
/// receiving turn text).
fn log_include_text_widening(
    principal: &PrincipalId,
    kind: &str,
    name: &str,
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) {
    for hook in validation::widened_include_text(old, new) {
        tracing::info!(
            admin = %principal.0, kind, name = %name, hook = hook.dotted(),
            "admin registry hook include_text widened"
        );
    }
}

/// One `info` audit line per PUT that newly turns `include_content` on (the capability starts receiving raw tool results).
fn log_include_content_widening(
    principal: &PrincipalId,
    kind: &str,
    name: &str,
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) {
    for hook in validation::widened_include_content(old, new) {
        tracing::info!(
            admin = %principal.0, kind, name = %name, hook = hook.dotted(),
            "admin registry hook include_content widened"
        );
    }
}

/// One `info` audit line per PUT that newly turns `include_rich` on (the capability starts receiving the turn's attachments and links).
fn log_include_rich_widening(
    principal: &PrincipalId,
    kind: &str,
    name: &str,
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) {
    for hook in validation::widened_include_rich(old, new) {
        tracing::info!(
            admin = %principal.0, kind, name = %name, hook = hook.dotted(),
            "admin registry hook include_rich widened"
        );
    }
}

/// One `info` audit line per PUT that newly turns `include_metadata` on (the capability starts learning tool names, outcomes,
/// durations and token counts).
fn log_include_metadata_widening(
    principal: &PrincipalId,
    kind: &str,
    name: &str,
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) {
    for hook in validation::widened_include_metadata(old, new) {
        tracing::info!(
            admin = %principal.0, kind, name = %name, hook = hook.dotted(),
            "admin registry hook include_metadata widened"
        );
    }
}

/// One `info` audit line per PUT that newly turns `include_result` on (the capability starts receiving finished tasks' result text).
fn log_include_result_widening(
    principal: &PrincipalId,
    kind: &str,
    name: &str,
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) {
    for hook in validation::widened_include_result(old, new) {
        tracing::info!(
            admin = %principal.0, kind, name = %name, hook = hook.dotted(),
            "admin registry hook include_result widened"
        );
    }
}

/// One `info` audit line per PUT that newly turns `by_handle` on (the capability starts receiving large attachments by handle).
fn log_by_handle_widening(
    principal: &PrincipalId,
    kind: &str,
    name: &str,
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) {
    for hook in validation::widened_by_handle(old, new) {
        tracing::info!(
            admin = %principal.0, kind, name = %name, hook = hook.dotted(),
            "admin registry hook by_handle widened"
        );
    }
}

/// One `info` audit line per PUT that newly turns `retain` on (the capability starts having the text it derives stored in the database).
fn log_retain_widening(
    principal: &PrincipalId,
    kind: &str,
    name: &str,
    old: Option<&std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>>,
    new: &std::collections::BTreeMap<String, kubeclaw_store::hook_config::HookConfig>,
) {
    for hook in validation::widened_retain(old, new) {
        tracing::info!(
            admin = %principal.0, kind, name = %name, hook = hook.dotted(),
            "admin registry hook retain widened"
        );
    }
}

/// One `info` audit line per PUT that newly declares `kubeclaw.on_tool_call` (the capability starts receiving tool arguments).
fn log_on_tool_call_widening(principal: &PrincipalId, name: &str, old_hooks: Option<&[String]>, new_hooks: &[String]) {
    if validation::newly_declares_on_tool_call(old_hooks, new_hooks) {
        tracing::info!(
            admin = %principal.0, kind = "capability", name = %name, hook = "kubeclaw.on_tool_call",
            "admin registry hook on_tool_call widened"
        );
    }
}

// ---------- tools ----------

/// Spec §4.2: every capability a manifest's `uses` names must be registered.
// ponytail: check-then-write TOCTOU -- a named capability could be deleted
// between this check and the put. Acceptable: dangling refs are reachable via
// delete anyway (spec §4.2 allows deleting a referenced capability), and the
// gateway refuses unknown targets at call time.
async fn refuse_unregistered_uses(
    pool: &sqlx::PgPool,
    uses: &kubeclaw_store::registry::Uses,
) -> Result<(), AdminError> {
    if uses.capabilities.is_empty() {
        return Ok(());
    }
    let found: Vec<String> =
        kubeclaw_store::registry::existing_capability_names(pool, &uses.capabilities)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "uses.capabilities existence check failed");
                AdminError::internal()
            })?;
    let missing: Vec<&String> = uses
        .capabilities
        .iter()
        .filter(|n| !found.contains(n))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(invalid_manifest("uses.capabilities names a capability that is not registered").with_field("uses.capabilities"))
    }
}

/// Names of the OPERATOR services (owner NULL). A manifest's `credentials` may name one: it is resolved at dispatch (spec 5.1). A
/// user's own service is never a valid manifest credential.
async fn operator_service_names(
    pool: &sqlx::PgPool,
) -> Result<std::collections::HashSet<String>, AdminError> {
    let names: Vec<String> =
        kubeclaw_store::service::operator_service_names(pool)
            .await
            .map_err(|_| AdminError::internal())?;
    Ok(names.into_iter().collect())
}

/// The schema step of a manifest PUT, answered in the route's own shape (`unknown_field` for an unknown property).
fn precheck(kind: SchemaKind, body: &serde_json::Value) -> Result<(), AdminError> {
    validate(kind, body).map_err(|e| schema_error(&e))
}

fn validate_tool_manifest(
    body: &serde_json::Value,
    catalog: &kubeclaw_broker::Catalog,
    service_names: &std::collections::HashSet<String>,
) -> Result<ToolManifest, String> {
    validate(SchemaKind::ManifestTool, body).map_err(|e| e.to_string())?;
    let manifest: ToolManifest = serde_json::from_value(body.clone())
        .map_err(|_| "manifest passed schema validation but failed to parse".to_string())?;
    if validation::is_reserved_name(&manifest.name) {
        return Err("the name uses the reserved 'kubeclaw' namespace".to_string());
    }
    let unknown = validation::unknown_credential_ids_excluding_services(
        &manifest.credentials,
        catalog,
        service_names,
    );
    if !unknown.is_empty() {
        return Err("credentials names an entry that is not in the broker catalog".to_string());
    }
    let tunnel_or_verify_ids =
        validation::tunnel_or_verify_credential_ids(&manifest.credentials, catalog);
    if !tunnel_or_verify_ids.is_empty() {
        return Err("credentials names a tunnel or verify-only catalog entry, which a tool manifest may never hold".to_string());
    }
    let name_errs = validation::uses_name_errors(&manifest.name, &manifest.uses);
    if !name_errs.is_empty() {
        return Err(name_errs.join("; "));
    }
    if manifest.user_services {
        if let Some(msg) = validation::user_services_schema_error(&manifest.args_json_schema) {
            return Err(msg.to_string());
        }
    }
    let claim_errs = validation::identity_claims_errors(manifest.identity_claims.as_ref());
    if !claim_errs.is_empty() {
        return Err(claim_errs.join("; "));
    }
    let collisions =
        validation::gateway_env_collisions(&manifest.credentials, &manifest.uses, catalog);
    if !collisions.is_empty() {
        return Err(format!(
            "uses.llm is true but a declared credential's base_url_envs sets {collisions:?}, \
             which the kubeclaw-gateway catalog entry also sets"
        ));
    }
    let reserved = validation::reserved_env_collisions(&manifest.credentials, catalog);
    if !reserved.is_empty() {
        return Err(format!(
            "a declared credential's base_url_envs sets {reserved:?}, which the coordinator reserves \
             on every tool Job for the delegation token or the gateway URL"
        ));
    }
    // `manifest-tool.schema.json`'s own `args_json_schema` check only
    // proves the value is a JSON object, not that it is a well-formed
    // schema declaring "type": "object" -- both of those are required
    // before this ever reaches the Anthropic API's `input_schema` (see
    // `kubeclaw_proto::validate_args_json_schema`'s doc comment).
    validate_args_json_schema(&manifest.args_json_schema)?;
    if let Some(exec) = &manifest.exec {
        // The deadline the Job will have: the background lifetime as requested (the operator ceiling is applied at start and is not
        // known here), else `timeout_seconds` (docs/specs/2026-11-26-v2-exec-templates.md E12).
        let deadline = manifest
            .background
            .map(|b| i64::from(b.deadline_seconds))
            .unwrap_or_else(|| i64::from(manifest.timeout_seconds));
        let t = crate::jobs::exec_template::validate(exec, &manifest.args_json_schema, manifest.needs_workspace, deadline)?;
        if !t.allow_dash.is_empty() {
            tracing::warn!(
                kind = "tool", name = %manifest.name, allow_dash = ?t.allow_dash,
                "an exec tool allows argument values that start with \"-\"; the command it runs must treat them as values, not options"
            );
        }
    }
    Ok(manifest)
}

fn log_tool_put(principal: &PrincipalId, m: &ToolManifest, outcome: &PutOutcome) {
    let outcome_str = match outcome {
        PutOutcome::Created => "created",
        PutOutcome::Updated { .. } => "updated",
    };
    tracing::info!(
        admin = %principal.0, kind = "tool", name = %m.name, action = "put",
        outcome = outcome_str, image = %m.image,
        "admin registry put"
    );
    if let PutOutcome::Updated {
        old_credentials, ..
    } = outcome
    {
        if let Some((old, new)) =
            validation::credential_diff_for_log(Some(old_credentials), &m.credentials)
        {
            tracing::info!(
                admin = %principal.0, kind = "tool", name = %m.name,
                old_credentials = ?old, new_credentials = ?new,
                "admin registry credential set changed"
            );
        }
    }
    let old = match outcome {
        PutOutcome::Updated {
            old_identity_claims,
            ..
        } => old_identity_claims.as_ref(),
        PutOutcome::Created => None,
    };
    log_identity_claims_widening(principal, "tool", &m.name, old, m.identity_claims.as_ref());
}

pub async fn put_tool_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<serde_json::Value>,
) -> Result<Response, AdminError> {
    let service_names = operator_service_names(&state.pool).await?;
    precheck(SchemaKind::ManifestTool, &body)?;
    let mut manifest = validate_tool_manifest(&body, &state.catalog, &service_names).map_err(invalid_manifest)?;
    let mut scopes = Vec::new();
    if !manifest.volumes.is_empty() {
        // docs/specs/2026-11-26-v2-managed-volumes.md V4: a background tool refuses volumes this cycle (the lease would have to outlive the
        // reconcile loop). Errors are the volume routes' shape: `invalid_volume` with the member in `field`.
        if manifest.background.is_some() {
            return Err(super::volume_routes::invalid("volumes", "a background tool (background_deadline_seconds) may not mount volumes"));
        }
        super::volume_routes::check_decls(&manifest.volumes, false).map_err(|(field, msg)| super::volume_routes::invalid(&field, msg))?;
        let classes = super::volume_routes::load_classes(&state.pool, &manifest.volumes).await?;
        manifest.volumes = super::volume_routes::resolve_decls(&manifest.volumes, &classes, manifest.parallel_safe)
            .map_err(|(field, msg)| super::volume_routes::invalid(&field, msg))?;
        scopes = super::volume_routes::scopes_of(&classes);
    }
    if manifest.name != name {
        return Err(name_mismatch("name"));
    }

    refuse_unregistered_uses(&state.pool, &manifest.uses).await?;

    // V4: naming a volume class the stored manifest did not needs `admin:volumes` too. The permission is looked up here; the comparison with
    // the pre-image happens inside `put_tool_guarded`'s locked transaction (the same advisory lock and read as the credential diff), so a
    // concurrent put of the same tool cannot slip a class past it.
    let may_add = manifest.volumes.is_empty() || super::volume_routes::may_add_classes(&state, principal).await?;
    let outcome = registry::put_tool_guarded(&state.pool, &manifest, may_add, &scopes)
        .await
        .map_err(|e| super::volume_routes::put_error(e, "tool"))?;
    let status = match outcome {
        PutOutcome::Created => StatusCode::CREATED,
        PutOutcome::Updated { .. } => StatusCode::OK,
    };
    log_tool_put(&principal, &manifest, &outcome);
    let mut warnings = validation::identity_claims_warnings(manifest.identity_claims.as_ref());
    warnings.extend(validation::background_warnings(
        manifest.background.as_ref(),
        state.background_max_seconds,
    ));
    warnings.extend(validation::parallel_safe_warnings(&manifest));
    warnings.extend(validation::scratch_warnings(
        manifest.scratch_mib,
        state.tool_scratch_max_mib,
    ));
    warnings.extend(validation::shm_warnings(
        manifest.shm_mib,
        &manifest.resources,
        state.tool_shm_max_mib,
    ));
    warnings.extend(validation::egress_profile_warnings(
        &manifest.name,
        &manifest.image,
        &state.egress_profiles,
    ));
    warnings.extend(validation::llm_credential_warnings("tool", &manifest.name, &manifest.credentials, &state.llm_credential_ids));
    let stored = registry::get_tool(&state.pool, &manifest.name)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(AdminError::internal)?;
    put_response(status, &stored, warnings)
}

pub async fn get_tool_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<ToolManifest>, AdminError> {
    registry::get_tool(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?
        .map(Json)
        .ok_or_else(|| AdminError::not_found("no such tool"))
}

pub async fn list_tools_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<ToolManifest>>, AdminError> {
    let page = q.page().resolve()?;
    let tools = registry::list_tools(&state.pool)
        .await
        .map_err(|_| AdminError::internal())?;
    Ok(Json(Page::from_all(tools, &page, |t| vec![t.name.clone()])))
}

pub async fn delete_tool_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let deleted = registry::delete_tool(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?;
    if deleted {
        tracing::info!(admin = %principal.0, kind = "tool", name = %name, action = "delete", "admin registry delete");
    } else {
        super::strict::log_absent_delete("DELETE /admin/registry/tools/:name", &name);
    }
    // Repeating a delete (or deleting a name that never existed: the two cannot be told apart) is `204` too.
    Ok(StatusCode::NO_CONTENT)
}

// ---------- capabilities ----------

pub const WORKLOAD_TAKEN_MSG: &str = "workload (namespace, service_account) is already declared by another capability; use a dedicated ServiceAccount per capability";

fn parse_capability_manifest(body: &serde_json::Value) -> Result<CapabilityManifest, String> {
    validate(SchemaKind::ManifestCapability, body).map_err(|e| e.to_string())?;
    serde_json::from_value(body.clone())
        .map_err(|_| "manifest passed schema validation but failed to parse".to_string())
}

/// R3. `endpoint` is validated on PUT for the scheme (every manifest) and, for a manifest that declares `workload`
/// (G6a), the host must be exactly `<svc>.<workload.namespace>.svc.cluster.local` and `workload.namespace` may not
/// be the coordinator's own namespace. A LEGACY manifest's host is still not checked: its safety rests on the
/// coordinator-egress `NetworkPolicy` (deploy/base/coordinator.yaml, selector `kubeclaw.io/role: capability`), which
/// is what actually constrains where the coordinator can dial at runtime. Stored manifests are never re-validated (R216).
/// A manifest with `upstream` has already passed `validation::upstream_errors` (host and port against the catalog entry).
fn validate_parsed_capability(
    mut manifest: CapabilityManifest,
    catalog: &kubeclaw_broker::Catalog,
    kubeclaw_namespace: &str,
    service_names: &std::collections::HashSet<String>,
) -> Result<CapabilityManifest, String> {
    if validation::is_reserved_name(&manifest.name) {
        return Err("the name uses the reserved 'kubeclaw' namespace".to_string());
    }
    let unknown_creds = validation::unknown_credential_ids_excluding_services(
        &manifest.credentials,
        catalog,
        service_names,
    );
    if !unknown_creds.is_empty() {
        return Err("credentials names an entry that is not in the broker catalog".to_string());
    }
    let tunnel_or_verify_ids =
        validation::tunnel_or_verify_credential_ids(&manifest.credentials, catalog);
    if !tunnel_or_verify_ids.is_empty() {
        return Err("credentials names a tunnel or verify-only catalog entry, which a capability manifest may never hold".to_string());
    }
    let unknown_hooks = validation::unknown_hooks(&manifest.hooks);
    if !unknown_hooks.is_empty() {
        return Err("hooks names an unknown hook".to_string());
    }
    let doubled = validation::doubly_declared_hooks(&manifest.hooks);
    if !doubled.is_empty() {
        return Err(format!(
            "hook(s) declared in both the kubeclaw/ and kubeclaw. spellings: {doubled:?}; declare each hook once"
        ));
    }
    let hc_errs = validation::hook_config_errors(&manifest.hooks, &manifest.hook_config);
    if !hc_errs.is_empty() {
        return Err(hc_errs.join("; "));
    }
    validation::dedupe_hook_mime(&mut manifest.hook_config);
    let name_errs = validation::uses_name_errors(&manifest.name, &manifest.uses);
    if !name_errs.is_empty() {
        return Err(name_errs.join("; "));
    }
    let claim_errs = validation::identity_claims_errors(manifest.identity_claims.as_ref());
    if !claim_errs.is_empty() {
        return Err(claim_errs.join("; "));
    }
    let uc_errs = validation::user_credentials_errors(&manifest.user_credentials);
    if !uc_errs.is_empty() {
        return Err(uc_errs.join("; "));
    }
    let endpoint_errs = validation::endpoint_errors(&manifest.endpoint, manifest.workload.as_ref());
    if !endpoint_errs.is_empty() {
        return Err(endpoint_errs.join("; "));
    }
    if let Some(w) = &manifest.workload {
        if w.namespace == kubeclaw_namespace {
            return Err(format!(
                "workload.namespace must not be the kubeclaw namespace {kubeclaw_namespace:?}; a capability that runs there uses the legacy manual service-token path"
            ));
        }
    }
    Ok(manifest)
}

/// One INFO line when the stored `tool_timeouts` set differs from the one before the put (a create counts as a change from empty).
fn log_tool_timeouts_changed(principal: &PrincipalId, before: Option<&CapabilityManifest>, m: &CapabilityManifest) {
    let old = before.map(|b| &b.tool_timeouts);
    if old.unwrap_or(&Default::default()) == &m.tool_timeouts {
        return;
    }
    tracing::info!(
        admin = %principal.0, kind = "capability", name = %m.name,
        tool_timeouts = m.tool_timeouts.len(),
        "admin registry tool timeouts changed"
    );
}

fn log_capability_put(principal: &PrincipalId, m: &CapabilityManifest, outcome: &PutOutcome) {
    let outcome_str = match outcome {
        PutOutcome::Created => "created",
        PutOutcome::Updated { .. } => "updated",
    };
    tracing::info!(
        admin = %principal.0, kind = "capability", name = %m.name, action = "put",
        outcome = outcome_str, image = %m.image, workload = ?m.workload, tools = m.tools.is_some(),
        tool_timeouts = m.tool_timeouts.len(),
        "admin registry put"
    );
    if let PutOutcome::Updated {
        old_credentials,
        old_user_credentials,
        ..
    } = outcome
    {
        if let Some((old, new)) =
            validation::credential_diff_for_log(Some(old_credentials), &m.credentials)
        {
            tracing::info!(
                admin = %principal.0, kind = "capability", name = %m.name,
                old_credentials = ?old, new_credentials = ?new,
                "admin registry credential set changed"
            );
        }
        if old_user_credentials != &m.user_credentials {
            tracing::info!(
                admin = %principal.0, kind = "capability", name = %m.name,
                old_user_credentials = ?old_user_credentials, new_user_credentials = ?m.user_credentials,
                "admin registry user credential set changed"
            );
        }
    }
    let old = match outcome {
        PutOutcome::Updated {
            old_identity_claims,
            ..
        } => old_identity_claims.as_ref(),
        PutOutcome::Created => None,
    };
    log_identity_claims_widening(
        principal,
        "capability",
        &m.name,
        old,
        m.identity_claims.as_ref(),
    );
    let old_hook_config = match outcome {
        PutOutcome::Updated {
            old_hook_config, ..
        } => Some(old_hook_config),
        PutOutcome::Created => None,
    };
    log_include_text_widening(
        principal,
        "capability",
        &m.name,
        old_hook_config,
        &m.hook_config,
    );
    log_include_content_widening(
        principal,
        "capability",
        &m.name,
        old_hook_config,
        &m.hook_config,
    );
    log_include_rich_widening(
        principal,
        "capability",
        &m.name,
        old_hook_config,
        &m.hook_config,
    );
    log_include_metadata_widening(
        principal,
        "capability",
        &m.name,
        old_hook_config,
        &m.hook_config,
    );
    log_include_result_widening(
        principal,
        "capability",
        &m.name,
        old_hook_config,
        &m.hook_config,
    );
    log_by_handle_widening(
        principal,
        "capability",
        &m.name,
        old_hook_config,
        &m.hook_config,
    );
    log_retain_widening(
        principal,
        "capability",
        &m.name,
        old_hook_config,
        &m.hook_config,
    );
}

/// A capability's `svc:<cap>` principal keeps its role bindings (credential grants, llm:*, ...) across manifest
/// PUTs, and whichever ServiceAccount the manifest names inherits them at exchange. So a PUT that sets or CHANGES
/// `workload` on a capability whose principal holds any effective grants is an escalation unless the actor
/// dominates those grants -- the same guard the role/binding routes apply (403 + the NotDominated body, nothing
/// stored). Removing `workload` only reduces access and is never checked. A deleted capability's principal is
/// retired with its bindings, so re-creating the name has nothing to inherit.
async fn guard_workload_change(
    state: &AdminState,
    actor: PrincipalId,
    manifest: &CapabilityManifest,
) -> Result<(), AdminError> {
    let Some(new) = &manifest.workload else {
        return Ok(());
    };
    let internal = |e: anyhow::Error| {
        tracing::error!(error = ?e, capability = ?manifest.name, "workload-change escalation check failed");
        AdminError::internal()
    };
    let old = registry::get_capability(&state.pool, &manifest.name)
        .await
        .map_err(internal)?
        .and_then(|m| m.workload);
    if old.as_ref() == Some(new) {
        return Ok(());
    }
    let Some(svc_id) = kubeclaw_store::identity::service_principal_id(&state.pool, &manifest.name)
        .await
        .map_err(internal)?
    else {
        return Ok(());
    };
    let actor_grants = state
        .policy
        .effective_grants(actor)
        .await
        .map_err(internal)?;
    let target_grants = state
        .policy
        .effective_grants(PrincipalId(svc_id))
        .await
        .map_err(internal)?;
    if let Some(err) = escalation::not_dominated(&actor_grants, &target_grants) {
        escalation::log_refusal(&state.pool, actor, "capability", &manifest.name, "set_workload", &err).await;
        return Err(AdminError::forbidden_because(
            "escalation_refused",
            err.to_string(),
        ));
    }
    Ok(())
}

pub async fn put_capability_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<serde_json::Value>,
) -> Result<Response, AdminError> {
    // #133, before the schema so the error carries `field: name`. New puts only: stored manifests are never re-validated.
    if let Some(n) = body.get("name").and_then(|n| n.as_str()) {
        let errs = validation::capability_name_errors(n);
        if !errs.is_empty() {
            return Err(AdminError::bad_request("invalid_name", errs.join("; ")).with_field("name"));
        }
    }
    let service_names = operator_service_names(&state.pool).await?;
    precheck(SchemaKind::ManifestCapability, &body)?;
    let manifest = parse_capability_manifest(&body).map_err(invalid_manifest)?;
    if let Some(message) = validation::upstream_errors(&manifest, &state.catalog) {
        return Err(AdminError::bad_request("invalid_manifest", message).with_field("upstream"));
    }
    let mut manifest = manifest;
    manifest.tools = registry::normalize_tools(manifest.tools.take());
    if let Some(message) = validation::tools_errors(&manifest) {
        return Err(AdminError::bad_request("invalid_manifest", message).with_field("tools"));
    }
    if let Some(message) = validation::tool_timeouts_errors(&manifest) {
        return Err(AdminError::bad_request("invalid_manifest", message).with_field("tool_timeouts"));
    }
    let manifest = validate_parsed_capability(manifest, &state.catalog, &state.kubeclaw_namespace, &service_names)
        .map_err(invalid_manifest)?;
    if manifest.name != name {
        return Err(name_mismatch("name"));
    }

    // D6 (before any 403, so malformed input is a 400 and never a permission probe): a mandatory guard never receives user credentials.
    if let Some(message) = validation::mandatory_user_credentials_conflict(
        &manifest.name,
        &manifest.hooks,
        &manifest.hook_config,
        &manifest.user_credentials,
    ) {
        return Err(AdminError::bad_request("mandatory_guard_user_credentials", message).with_field("user_credentials"));
    }

    refuse_unregistered_uses(&state.pool, &manifest.uses).await?;

    guard_workload_change(&state, principal, &manifest).await?;

    // docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.2: this read DECIDES an authorization, so a failure is a 500 (fail closed). It
    // also supplies the old `hooks` for the on_tool_call warning and the old `hook_config` for the scope log.
    let stored_before = registry::get_capability(&state.pool, &manifest.name).await.map_err(|e| {
        tracing::error!(error = ?e, capability = ?manifest.name, "reading the stored manifest for the mandatory-scope check failed");
        AdminError::internal()
    })?;
    let old_mandatory = stored_before
        .as_ref()
        .is_some_and(|m| !kubeclaw_store::hook_config::mandatory_guard_hooks(&m.hooks, &m.hook_config).is_empty());
    let new_mandatory = !kubeclaw_store::hook_config::mandatory_guard_hooks(&manifest.hooks, &manifest.hook_config).is_empty();
    if old_mandatory || new_mandatory {
        let action = if old_mandatory { "replace_mandatory_scope" } else { "set_mandatory_scope" };
        require_roles_for_mandatory_scope(&state, principal, &manifest.name, action).await?;
    }
    let old_hooks: Option<Vec<String>> = stored_before.as_ref().map(|m| m.hooks.clone());

    // Warnings are computed against the surface stored BEFORE the put: a changed manifest clears it. A failed read only costs the
    // (informational) surface warnings.
    let prior_surface: Option<crate::capability::tool_policy::ToolSurface> =
        match kubeclaw_store::capability_health::get_tool_surface(&state.pool, &manifest.name).await {
            Ok(row) => row.and_then(|r| r.tool_surface).and_then(|v| serde_json::from_value(v).ok()),
            Err(e) => {
                tracing::warn!(error = ?e, capability = ?manifest.name, "reading the tool surface for PUT warnings failed");
                None
            }
        };

    let (outcome, svc_id) =
        match registry::put_capability_with_principal(&state.pool, &manifest).await {
            Ok(o) => o,
            Err(e) if e.downcast_ref::<registry::WorkloadTaken>().is_some() => {
                return Err(AdminError::conflict("workload_taken", WORKLOAD_TAKEN_MSG).with_field("workload"));
            }
            Err(e) => {
                tracing::error!(error = ?e, capability = ?manifest.name, "capability put failed");
                return Err(AdminError::internal());
            }
        };
    let status = match outcome {
        PutOutcome::Created => StatusCode::CREATED,
        PutOutcome::Updated { .. } => StatusCode::OK,
    };
    // G6c SD12: a new or CHANGED manifest resets health to `unknown` (the put transaction already deleted the row).
    if matches!(
        outcome,
        PutOutcome::Created
            | PutOutcome::Updated {
                manifest_changed: true,
                ..
            }
    ) {
        state.health.reset(&manifest.name);
    }
    log_capability_put(&principal, &manifest, &outcome);
    log_tool_timeouts_changed(&principal, stored_before.as_ref(), &manifest);
    log_on_tool_call_widening(&principal, &manifest.name, old_hooks.as_deref(), &manifest.hooks);
    log_mandatory_scope_set(&principal, stored_before.as_ref(), &manifest);
    let mut warnings = validation::identity_claims_warnings(manifest.identity_claims.as_ref());
    warnings.extend(validation::endpoint_warnings(&manifest.endpoint));
    warnings.extend(validation::external_endpoint_warnings(
        &manifest.endpoint,
        manifest.workload.as_ref(),
        manifest.upstream.as_ref(),
    ));
    warnings.extend(validation::on_tool_call_warnings(&manifest.name, old_hooks.as_deref(), &manifest.hooks));
    warnings.extend(validation::parallel_tools_warnings(&manifest));
    warnings.extend(validation::tools_allow_warnings(&manifest));
    warnings.extend(validation::tools_surface_warnings(manifest.tools.as_ref(), prior_surface.as_ref()));
    warnings.extend(validation::tool_timeouts_warnings(
        &manifest,
        state.capability_tool_timeout_max_seconds,
        prior_surface.as_ref(),
    ));
    warnings.extend(validation::mandatory_scope_warnings(
        &manifest.name,
        &manifest.hooks,
        &manifest.hook_config,
        manifest.identity_claims.as_ref(),
        &manifest.uses,
    ));
    warnings.extend(validation::reply_rich_warnings(&manifest.hooks, &manifest.hook_config));
    if let Some(svc_id) = svc_id {
        // The principal was created (or found) by the put itself; the default buckets are (re)ensured here (spec
        // §6.4): no bucket = unmetered. A failure is a 500 with the manifest stored, and an idempotent re-put repairs it.
        super::service_principal::ensure_default_buckets(&state, svc_id).await?;
        let principal_status =
            kubeclaw_store::identity::service_principal_status(&state.pool, &manifest.name)
                .await
                .map_err(|e| {
                    tracing::error!(error = ?e, capability = ?manifest.name, "workload principal status after put failed");
                    AdminError::internal()
                })?;
        warnings.extend(validation::workload_warnings(
            &manifest.name,
            principal_status.as_deref(),
        ));
        if !manifest.credentials.is_empty() {
            // One read of the principal's raw grants (no audit row). A failure downgrades to no warning: the put
            // already succeeded and the warning is informational (spec §10).
            match state.policy.effective_grants(PrincipalId(svc_id)).await {
                Ok(grants) => warnings.extend(validation::ungranted_credential_warnings(
                    &manifest.name,
                    &manifest.credentials,
                    &grants,
                )),
                Err(e) => {
                    tracing::error!(error = ?e, capability = ?manifest.name, "reading the service principal's grants for the credential warning failed")
                }
            }
        }
    }
    let mut declared = manifest.credentials.clone();
    declared.extend(manifest.upstream.as_ref().map(|u| u.credential.clone()));
    warnings.extend(validation::llm_credential_warnings("capability", &manifest.name, &declared, &state.llm_credential_ids));
    let stored = registry::get_capability(&state.pool, &manifest.name)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(AdminError::internal)?;
    let row = kubeclaw_store::capability_health::get(&state.pool, &manifest.name)
        .await
        .map_err(|_| AdminError::internal())?;
    put_response(status, &view_of(stored, row.as_ref()), warnings)
}

/// A capability manifest plus its health (G6c, spec section 12): the manifest members are flattened, byte-for-byte as before.
#[derive(serde::Serialize)]
pub(super) struct CapabilityView {
    #[serde(flatten)]
    manifest: CapabilityManifest,
    health: HealthView,
}

fn view_of(manifest: CapabilityManifest, row: Option<&HealthRow>) -> CapabilityView {
    CapabilityView {
        manifest,
        health: row
            .map(HealthView::from_row)
            .unwrap_or_else(HealthView::unknown),
    }
}

pub async fn get_capability_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<CapabilityView>, AdminError> {
    let manifest = registry::get_capability(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(|| AdminError::not_found("no such capability"))?;
    let row = kubeclaw_store::capability_health::get(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?;
    Ok(Json(view_of(manifest, row.as_ref())))
}

pub async fn list_capabilities_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<CapabilityView>>, AdminError> {
    let page = q.page().resolve()?;
    let manifests = registry::list_capabilities(&state.pool)
        .await
        .map_err(|_| AdminError::internal())?;
    let rows = kubeclaw_store::capability_health::list_by_name(&state.pool)
        .await
        .map_err(|_| AdminError::internal())?;
    let manifests = Page::from_all(manifests, &page, |m| vec![m.name.clone()]);
    Ok(Json(Page {
        items: manifests
            .items
            .into_iter()
            .map(|m| {
                let row = rows.get(&m.name);
                view_of(m, row)
            })
            .collect(),
        next_cursor: manifests.next_cursor,
    }))
}

pub async fn delete_capability_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    // docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.2: deleting a capability with a mandatory guard needs admin:roles too. Checked
    // before the retirement, which is a side effect that must not happen on a refused delete.
    let stored_before = registry::get_capability(&state.pool, &name).await.map_err(|e| {
        tracing::error!(error = ?e, capability = ?name, "reading the stored manifest for the mandatory-scope check failed");
        AdminError::internal()
    })?;
    if stored_before
        .as_ref()
        .is_some_and(|m| !kubeclaw_store::hook_config::mandatory_guard_hooks(&m.hooks, &m.hook_config).is_empty())
    {
        require_roles_for_mandatory_scope(&state, principal, &name, "delete_mandatory_scope").await?;
    }
    // Retire FIRST (idempotent; over-retiring is safe). If it fails, the
    // manifest stays in place and the operator can retry the delete -- a
    // retry after a manifest-only delete would 404 and never retire.
    // `false` (no principal) is fine: proceed.
    match kubeclaw_store::identity::retire_service_principal(&state.pool, &name).await {
        Ok(_) => {}
        // A name that is not a valid service-principal name cannot have one.
        Err(e)
            if e.downcast_ref::<kubeclaw_store::rbac::InvalidUserInput>()
                .is_some() => {}
        Err(e) => {
            tracing::error!(error = ?e, capability = ?name, "retiring the service principal before capability delete failed");
            return Err(AdminError::internal());
        }
    }
    let deleted = registry::delete_capability(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?;
    if deleted {
        state.health.forget(&name);
        tracing::info!(admin = %principal.0, kind = "capability", name = %name, action = "delete", "admin registry delete");
    } else {
        super::strict::log_absent_delete("DELETE /admin/registry/capabilities/:name", &name);
    }
    // Repeating a delete (or deleting a name that never existed: the two cannot be told apart) is `204` too.
    Ok(StatusCode::NO_CONTENT)
}

// ---------- channels ----------

/// The ONLY two placeholders `basestring_template` may contain -- any
/// other `{...}` substring is an operator typo the schema cannot catch
/// (it validates shape, not template semantics) and must be rejected at
/// write time, not discovered the first time a real webhook arrives and
/// every signature mismatches.
///
/// R-SW5 (controller ruling, security): both `{body}` and `{timestamp}`
/// are REQUIRED, each at least once -- not merely permitted. Without
/// `{body}` in the basestring, the HMAC the broker computes (Task 5)
/// proves nothing about the request's content: a captured, validly-signed
/// envelope could be replayed with an arbitrary body substituted in.
/// Without `{timestamp}`, the `timestamp_header` value itself is never
/// covered by the signature, so a forged timestamp header could be paired
/// with a genuine signature to bypass the replay/skew-window check
/// entirely. A template naming only one of the two (e.g. Slack's own
/// `v0:{timestamp}:{body}` minus either half) is rejected outright, with
/// an actionable message naming which is missing.
fn validate_basestring_template(template: &str) -> Result<(), String> {
    let mut rest = template;
    let mut has_timestamp = false;
    let mut has_body = false;
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open..].find('}') else {
            return Err("basestring_template has an unterminated '{' with no matching '}'".to_string());
        };
        let placeholder = &rest[open + 1..open + close];
        match placeholder {
            "timestamp" => has_timestamp = true,
            "body" => has_body = true,
            _ => {
                return Err("basestring_template names an unknown placeholder; only {timestamp} and {body} are recognised".to_string());
            }
        }
        rest = &rest[open + close + 1..];
    }
    if !has_timestamp || !has_body {
        return Err("basestring_template must contain both {timestamp} and {body} \
             at least once -- without {body} the signature proves nothing about the request \
             content, and without {timestamp} the timestamp header is unauthenticated, letting \
             a forged header bypass the replay-window check"
            .to_string());
    }
    Ok(())
}

fn validate_channel_manifest(
    body: &serde_json::Value,
    catalog: &kubeclaw_broker::Catalog,
) -> Result<ChannelManifest, String> {
    validate(SchemaKind::ManifestChannel, body).map_err(|e| e.to_string())?;
    let manifest: ChannelManifest = serde_json::from_value(body.clone())
        .map_err(|_| "manifest passed schema validation but failed to parse".to_string())?;
    if validation::is_reserved_name(&manifest.type_) {
        return Err("the type uses the reserved 'kubeclaw' namespace".to_string());
    }
    if manifest.verification == "signed_webhook" {
        // The schema already guarantees verification_config/basestring_template
        // are present and non-empty by this point (manifest-channel.schema.json's
        // if/then/else + verification_config.required) -- this checks the one
        // thing shape validation cannot: template placeholder semantics. A
        // missing/non-string basestring_template here would mean that
        // invariant was violated (future schema edit, call-order bug); fail
        // loudly with an internal-error message rather than silently
        // defaulting to "" (a failed/impossible case must never manufacture
        // a legitimate value).
        let template = manifest
            .verification_config
            .as_ref()
            .and_then(|c| c.get("basestring_template"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| {
                "internal error: a signed_webhook manifest passed schema validation without a \
                 string basestring_template"
                    .to_string()
            })?;
        validate_basestring_template(template)?;
    }
    // channel_manifest carries no `credentials` column (0003_registry.sql) --
    // there is nothing for unknown_credential_ids to check here. B4:
    // allowed_entries is checked instead, against the live catalog.
    let unknown = validation::unknown_allowed_entries(&manifest.allowed_entries, catalog);
    if !unknown.is_empty() {
        return Err("allowed_entries names an entry that is not in the broker catalog".to_string());
    }
    let mismatched = validation::mode_mismatched_allowed_entries(
        &manifest.allowed_entries,
        &manifest.credential_mode,
        catalog,
    );
    if !mismatched.is_empty() {
        return Err("allowed_entries names an entry incompatible with credential_mode".to_string());
    }
    Ok(manifest)
}

fn log_channel_put(principal: &PrincipalId, m: &ChannelManifest, outcome: &ChannelPutOutcome) {
    let outcome_str = match outcome {
        ChannelPutOutcome::Created => "created",
        ChannelPutOutcome::Updated { .. } => "updated",
    };
    tracing::info!(
        admin = %principal.0, kind = "channel", name = %m.type_, action = "put",
        outcome = outcome_str, image = ?m.image,
        "admin registry put"
    );
    if let ChannelPutOutcome::Updated {
        old_credential_mode,
        old_verification,
    } = outcome
    {
        if let Some(diff) = validation::channel_security_posture_diff_for_log(
            old_credential_mode,
            old_verification,
            &m.credential_mode,
            &m.verification,
        ) {
            tracing::info!(
                admin = %principal.0, kind = "channel", name = %m.type_,
                old_credential_mode = %diff.old_credential_mode,
                new_credential_mode = %diff.new_credential_mode,
                old_verification = %diff.old_verification,
                new_verification = %diff.new_verification,
                "admin registry channel security posture changed"
            );
        }
    }
}

/// The 409 for every write that would touch the system channel of the agent-run API (docs/specs/2026-12-02-v2-agent-run-api.md section 6).
/// `what` names the refused action.
pub(super) fn reserved_channel(what: &str) -> AdminError {
    AdminError::conflict(
        "reserved_channel",
        format!(
            "{what}: the channel type `{}` and the channel instance `{}` are reserved for the agent runs API",
            registry::API_CHANNEL_TYPE,
            registry::API_CHANNEL_INSTANCE
        ),
    )
}

pub async fn put_channel_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<serde_json::Value>,
) -> Result<Response, AdminError> {
    if name == registry::API_CHANNEL_TYPE {
        return Err(reserved_channel("the channel manifest cannot be replaced"));
    }
    precheck(SchemaKind::ManifestChannel, &body)?;
    let manifest = validate_channel_manifest(&body, &state.catalog).map_err(invalid_manifest)?;
    if manifest.type_ != name {
        return Err(name_mismatch("type"));
    }

    let outcome = registry::put_channel(&state.pool, &manifest)
        .await
        .map_err(|_| AdminError::internal())?;
    let status = match outcome {
        ChannelPutOutcome::Created => StatusCode::CREATED,
        ChannelPutOutcome::Updated { .. } => StatusCode::OK,
    };
    log_channel_put(&principal, &manifest, &outcome);
    let mut warnings = Vec::new();
    let attested = "adapter_attested";
    // A brand-new manifest has no previous verification: audited as `(new)`.
    let old_verification: Option<&str> = match &outcome {
        ChannelPutOutcome::Created => None,
        ChannelPutOutcome::Updated {
            old_verification, ..
        } => Some(old_verification.as_str()),
    };
    let flipped = match old_verification {
        None => manifest.verification == attested,
        Some(old) => {
            old != manifest.verification && (old == attested || manifest.verification == attested)
        }
    };
    if flipped {
        // ponytail: two statements, not one transaction -- `put_channel` owns its own transaction.
        if let Err(e) = kubeclaw_store::audit::insert_identity_audit(
            &state.pool,
            Some(principal.0),
            &format!("channel-manifest:{}", manifest.type_),
            "allow",
            &format!(
                "verification:{}->{}",
                old_verification.unwrap_or("(new)"),
                manifest.verification
            ),
            None,
        )
        .await
        {
            tracing::error!(error = %e, "channel verification flip committed but its audit row failed");
            return Err(AdminError::internal());
        }
    }
    if manifest.verification == attested && old_verification.is_some() {
        warnings = attested_flip_warnings(&state.pool, &manifest.type_).await;
    }
    if old_verification == Some(attested) && manifest.verification == "none" {
        warnings.push(format!(
            "channel type {:?} moved from adapter_attested to none: the unverified ceiling may be wider than the attested ceiling, so roles bound to its instances can now exceed what they had",
            manifest.type_
        ));
    }
    let stored = registry::get_channel(&state.pool, &manifest.type_)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(AdminError::internal)?;
    put_response(status, &stored, warnings)
}

/// Best-effort (a failed read only traces): every role bound to an instance of `type_` that the (now attested) ceiling
/// cuts, as `"<instance>: <verb> <resource>"`.
async fn attested_flip_warnings(pool: &sqlx::PgPool, type_: &str) -> Vec<String> {
    let rows: Result<Vec<(String, String)>, _> =
        kubeclaw_store::registry::channel_instance_roles_of_type(pool, type_).await;
    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "attested-flip warning read failed");
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for (instance, role) in rows {
        match super::binding_routes::ceiling_cap_warnings(
            pool,
            &role,
            "channel_instance",
            &instance,
        )
        .await
        {
            Ok((ws, _)) => out.extend(ws.into_iter().map(|w| format!("{instance}: {w}"))),
            Err(e) => tracing::warn!(error = %e, "attested-flip warning read failed"),
        }
    }
    out
}

pub async fn get_channel_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<ChannelManifest>, AdminError> {
    registry::get_channel(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?
        .map(Json)
        .ok_or_else(|| AdminError::not_found("no such channel"))
}

pub async fn list_channels_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<ChannelManifest>>, AdminError> {
    let page = q.page().resolve()?;
    let channels = registry::list_channels(&state.pool)
        .await
        .map_err(|_| AdminError::internal())?;
    Ok(Json(Page::from_all(channels, &page, |c| {
        vec![c.type_.clone()]
    })))
}

/// R7: `registry::delete_channel` returns `Err(InUse(_))` when a
/// `channel_instance` still references this type -- mapped to 409, and the
/// row is left in place (never deleted, by construction of the FK
/// violation itself).
pub async fn delete_channel_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    if name == registry::API_CHANNEL_TYPE {
        return Err(reserved_channel("the channel manifest cannot be deleted"));
    }
    match registry::delete_channel(&state.pool, &name).await {
        Ok(true) => {
            tracing::info!(admin = %principal.0, kind = "channel", name = %name, action = "delete", "admin registry delete");
            Ok(StatusCode::NO_CONTENT)
        }
        // Repeating a delete (or deleting a name that never existed: the two cannot be told apart) is `204` too.
        Ok(false) => {
            super::strict::log_absent_delete("DELETE /admin/registry/channels/:name", &name);
            Ok(StatusCode::NO_CONTENT)
        }
        Err(e) if e.downcast_ref::<registry::InUse>().is_some() => Err(AdminError::conflict(
            "in_use",
            "the channel is still used by a channel instance",
        )),
        Err(_) => Err(AdminError::internal()),
    }
}

#[cfg(test)]
mod validate_basestring_template_tests {
    use super::validate_basestring_template;

    /// Positive control for the two R-SW5 rejections below, and for the
    /// unknown-placeholder/unterminated-brace rejections: Slack's own
    /// real-world template, naming both required placeholders exactly
    /// once each, must be accepted.
    #[test]
    fn slacks_real_template_naming_both_required_placeholders_is_accepted() {
        assert!(validate_basestring_template("v0:{timestamp}:{body}").is_ok());
    }

    #[test]
    fn a_template_naming_an_unrecognised_placeholder_is_rejected() {
        let err = validate_basestring_template("{secret}:{body}").unwrap_err();
        assert!(err.contains("unknown placeholder") && !err.contains("secret"));
    }

    /// R-SW5: `{body}` is required, not merely permitted -- omitting it
    /// means the HMAC never covers the request content.
    #[test]
    fn a_template_missing_the_required_body_placeholder_is_rejected() {
        let err = validate_basestring_template("v0:{timestamp}").unwrap_err();
        assert!(err.contains("body"), "got: {err}");
    }

    /// R-SW5: `{timestamp}` is required, not merely permitted -- omitting
    /// it means the timestamp header is never covered by the signature,
    /// so a forged header could bypass the replay-window check.
    #[test]
    fn a_template_missing_the_required_timestamp_placeholder_is_rejected() {
        let err = validate_basestring_template("v0:{body}").unwrap_err();
        assert!(err.contains("timestamp"), "got: {err}");
    }

    /// A genuinely unterminated template: one `{` with NO `}` anywhere
    /// after it in the remaining string. (Code-review finding: an earlier
    /// version of this test used `"v0:{timestamp:{body}"`, which actually
    /// exercises the unknown-placeholder branch -- scanning from the first
    /// `{`, the string's one `}` closes it, yielding the "placeholder"
    /// `timestamp:{body`, not `timestamp` -- so the unterminated-brace
    /// error arm itself was never reached by any test.)
    #[test]
    fn a_template_with_a_genuinely_unterminated_brace_is_rejected() {
        let err = validate_basestring_template("v0:{timestamp").unwrap_err();
        assert!(err.contains("unterminated"), "got: {err}");
    }

    /// The input the original (misnamed) test used, kept and renamed: two
    /// `{` but only one `}` total -- the scan still finds a `}` for the
    /// first `{` (the string's only one), so this is caught as an unknown
    /// placeholder (`timestamp:{body`), not as unterminated. Documents
    /// that this shape is rejected, just via a different error arm than
    /// its name once implied.
    #[test]
    fn a_template_with_an_unbalanced_brace_count_is_caught_as_an_unknown_placeholder() {
        let err = validate_basestring_template("v0:{timestamp:{body}").unwrap_err();
        assert!(err.contains("unknown placeholder"), "got: {err}");
    }
}

#[cfg(test)]
mod put_response_tests {
    use super::*;

    #[tokio::test]
    async fn put_response_carries_the_resource_and_adds_warnings_only_when_there_are_some() {
        let body_of = |r: Response| async move {
            let status = r.status();
            let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            )
        };
        let res = serde_json::json!({"name": "t"});
        let (s, v) = body_of(put_response(StatusCode::CREATED, &res, vec![]).unwrap()).await;
        assert_eq!(
            (s, v),
            (StatusCode::CREATED, serde_json::json!({"name": "t"}))
        );
        let (s, v) =
            body_of(put_response(StatusCode::OK, &res, vec!["careful".into()]).unwrap()).await;
        assert_eq!(
            (s, v),
            (
                StatusCode::OK,
                serde_json::json!({"name": "t", "warnings": ["careful"]})
            )
        );
    }
}

/// The declarations of the tool, capability and channel type routes (the manifests are the published documents of
/// `crates/proto/schemas/`).
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const TOOL: &[&str] = &["invalid_manifest", "invalid_name", "name_mismatch", "invalid_volume", "escalation_refused"];
    const CAPABILITY: &[&str] = &[
        "invalid_manifest",
        "invalid_name",
        "name_mismatch",
        "escalation_refused",
        "mandatory_guard_user_credentials",
        "workload_taken",
        "unknown_workload",
    ];
    vec![
        doc("GET", "/admin/registry/tools", "List tool manifests, ordered by name.", "registry").paged().ok(200, page(r("Tool"))),
        doc("PUT", "/admin/registry/tools/:name", "Create or replace a tool manifest (201 created, 200 replaced; `warnings` rides along when there are any).", "registry")
            .body(r("ToolManifest"))
            .ok(201, r("ToolPut"))
            .ok(200, r("ToolPut"))
            .errors(TOOL),
        doc("GET", "/admin/registry/tools/:name", "One tool manifest.", "registry").ok(200, r("Tool")),
        doc("DELETE", "/admin/registry/tools/:name", "Delete a tool manifest (repeatable).", "registry").no_content(204),
        doc("GET", "/admin/registry/capabilities", "List capability manifests with their health, ordered by name.", "registry")
            .paged()
            .ok(200, page(r("Capability"))),
        doc("PUT", "/admin/registry/capabilities/:name", "Create or replace a capability manifest (201 created, 200 replaced; `warnings` rides along when there are any).", "registry")
            .body(r("CapabilityManifest"))
            .ok(201, r("CapabilityPut"))
            .ok(200, r("CapabilityPut"))
            .errors(CAPABILITY),
        doc("GET", "/admin/registry/capabilities/:name", "One capability manifest with its health.", "registry").ok(200, r("Capability")),
        doc("DELETE", "/admin/registry/capabilities/:name", "Delete a capability manifest (repeatable).", "registry")
            .no_content(204)
            .errors(&["escalation_refused"]),
        doc("GET", "/admin/registry/channels", "List channel type manifests, ordered by type.", "registry").paged().ok(200, page(r("Channel"))),
        doc("PUT", "/admin/registry/channels/:name", "Create or replace a channel type manifest (201 created, 200 replaced).", "registry")
            .body(r("ChannelManifest"))
            .ok(201, r("ChannelPut"))
            .ok(200, r("ChannelPut"))
            .errors(&["invalid_manifest", "invalid_name", "name_mismatch", "reserved_channel"]),
        doc("GET", "/admin/registry/channels/:name", "One channel type manifest.", "registry").ok(200, r("Channel")),
        doc("DELETE", "/admin/registry/channels/:name", "Delete a channel type manifest (repeatable; refused while an instance exists).", "registry")
            .no_content(204)
            .errors(&["in_use", "reserved_channel"]),
    ]
}
