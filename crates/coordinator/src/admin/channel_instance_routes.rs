//! `PUT|GET|DELETE /admin/channel-instances/:id`, `GET
//! /admin/channel-instances`, `POST /admin/channel-instances/:id/credential`
//! (spec docs/specs/2026-09-25-v2-registry-authz.md, A2/A4). Sibling
//! submodule of `admin::mod`, same shape as `registry_routes.rs`: per-kind
//! grant check before any validation or DB access, schema validation via
//! `kubeclaw_proto::validate` (never `jsonschema::validator_for` directly),
//! write via `kubeclaw_store::registry`, a structured log line for every
//! write -- never a credential.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_proto::{validate, SchemaKind};
use kubeclaw_store::rbac;
use kubeclaw_store::registry::{
    self, ChannelInstance, ChannelInstancePutOutcome, PutInstanceConflict, ScheduleInUse,
    TypeChanged,
};
use kubeclaw_store::{GroupPolicy, OutputSettings, PrincipalId, ToolLevel};

use super::error::AdminError;
use super::manifest_error::{name_mismatch, schema_error_as};
use super::strict::{NoBody, AdminPath, NoParams, PageParams, StrictJson, StrictPage, StrictQuery};
use super::pagination::{Page};
use super::access::Authed;
use super::{require_admin_grant, AdminState};
use kubeclaw_policy::Verb;
use crate::turn::system_prompt::system_prompt_problem;


const MEMBERS_WARNING: &str = "group_policy is members: in group conversations each sender's tool output is visible to every member of the group";

const OUTPUT_RESET_WARNING: &str = "output was omitted: the stored output settings were reset to the defaults (narrated replies, no tool activity)";

const RETENTION_RESET_WARNING: &str = "conversation_retention_days was omitted: the stored per-instance override was cleared and the deployment default (KUBECLAW_RETENTION_CONVERSATION_DAYS) applies";

const OUTPUT_DETAIL_GROUPS_WARNING: &str = "output: tool_activity_max is detail and detail_in_groups is true: in group conversations each tool call's arguments and results are sent to the adapter and visible to every member of the group";

/// Warned when `output.activity_members` is on but the instance cannot accept a conversation roster.
pub const ACTIVITY_MEMBERS_UNUSED_WARNING: &str = "output: activity_members is true but this instance is not adapter_attested with group_policy members: no conversation roster is accepted, so it has no effect";
const OUTPUT_THINKING_GROUPS_WARNING: &str = "output: thinking_max is stream and thinking_in_groups is true: in group conversations the model's thinking is sent to the adapter and visible to every member of the group";

/// Which install-wide channel verifiers the coordinator has wired (#61). Each is built only when its environment variables
/// are set (`bin/kubeclaw-coordinator.rs`); the runtime path fails closed (`identity_unavailable`) without one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelVerifiers {
    pub oidc: bool,
    pub matrix: bool,
    pub signed_webhook: bool,
}

impl ChannelVerifiers {
    /// Every verifier present. For test fixtures only: a production caller must derive the set from its
    /// configuration with [`Self::from_settings`].
    #[doc(hidden)]
    pub fn all_for_tests() -> Self {
        Self {
            oidc: true,
            matrix: true,
            signed_webhook: true,
        }
    }

    /// The set a coordinator with this configuration wires: the OIDC verifier needs all three of issuer, audience and
    /// JWKS URL; the Matrix and signed-webhook verifiers each need their one URL. `main` builds the verifiers under
    /// the same rules.
    pub fn from_settings(
        oidc_issuer: Option<&str>,
        oidc_audience: Option<&str>,
        broker_oidc_jwks_url: Option<&str>,
        broker_matrix_verify_url: Option<&str>,
        broker_verify_base_url: Option<&str>,
    ) -> Self {
        Self {
            oidc: oidc_issuer.is_some()
                && oidc_audience.is_some()
                && broker_oidc_jwks_url.is_some(),
            matrix: broker_matrix_verify_url.is_some(),
            signed_webhook: broker_verify_base_url.is_some(),
        }
    }

    /// The startup log line for channel OIDC verification.
    pub fn oidc_startup_line(&self) -> String {
        if self.oidc {
            "channel OIDC verification: configured".to_string()
        } else {
            format!("channel OIDC verification: not configured (set {OIDC_VARS})")
        }
    }

    /// Startup log lines for the other two install-wide verifiers.
    pub fn other_startup_lines(&self) -> [String; 2] {
        let line = |name: &str, on: bool, vars: &str| {
            if on {
                format!("channel {name} verification: configured")
            } else {
                format!("channel {name} verification: not configured (set {vars})")
            }
        };
        [
            line("matrix_event", self.matrix, MATRIX_VARS),
            line("signed_webhook", self.signed_webhook, SIGNED_WEBHOOK_VARS),
        ]
    }
}

const OIDC_VARS: &str =
    "KUBECLAW_OIDC_ISSUER, KUBECLAW_OIDC_AUDIENCE, KUBECLAW_BROKER_OIDC_JWKS_URL";
const MATRIX_VARS: &str = "KUBECLAW_BROKER_MATRIX_VERIFY_URL";
const SIGNED_WEBHOOK_VARS: &str = "KUBECLAW_BROKER_VERIFY_BASE_URL";

/// #61: refuses an instance whose manifest scheme needs a verifier the coordinator does not have. An `oidc` override on the
/// instance satisfies `oidc_jwt` (it brings its own verifier). `none` and `adapter_attested` need none.
fn check_verifier_configured(
    scheme: &str,
    has_oidc_override: bool,
    v: &ChannelVerifiers,
) -> Result<(), String> {
    let (ok, vars, what) = match scheme {
        "oidc_jwt" => (v.oidc || has_oidc_override, OIDC_VARS, "an oidc_jwt"),
        "matrix_event" => (v.matrix, MATRIX_VARS, "a matrix_event"),
        "signed_webhook" => (v.signed_webhook, SIGNED_WEBHOOK_VARS, "a signed_webhook"),
        _ => return Ok(()),
    };
    if ok {
        return Ok(());
    }
    let hint = if scheme == "oidc_jwt" {
        " or give this instance its own oidc override"
    } else {
        ""
    };
    Err(format!(
        "{what} channel needs a verifier and this coordinator has none configured: set {vars}{hint}, then register the instance"
    ))
}

/// Validates the PUT body against the rewritten schema (Task 11, A2) and
/// checks the URL id matches the body's own `id`. Returns the six fields
/// `put_channel_instance` needs -- as of risk 97 gap-closure that includes
/// the two new, optional `verification_credential`/`verification_namespace`
/// strings (schema: both `minLength: 1` when present, so an empty string
/// never slips through as "present"). A whitespace-only value (e.g. `" "`)
/// DOES satisfy `minLength: 1` -- the schema has no way to express "not
/// just whitespace" -- so this also trims and treats a blank-after-trim
/// value the same as absent (quality review finding #2): a copy-paste
/// mistake that leaves a stray space in the field must be caught here, at
/// PUT time, rather than sailing through as "present" only to fail three
/// layers later (a catalog-drift warning or a verify-time refusal).
type PutBody = (
    String,
    serde_json::Value,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<serde_json::Value>,
    Option<String>,
    Option<GroupPolicy>,
    OutputSettings,
    Option<i32>,
);

fn missing(field: &'static str) -> AdminError {
    AdminError::bad_request("missing_field", format!("the field `{field}` is required")).with_field(field)
}

fn validate_put_body(url_id: &str, body: &serde_json::Value) -> Result<PutBody, AdminError> {
    // `"output": null` and `"conversation_retention_days": null` mean absent.
    let stripped;
    let is_null = |k: &str| body.get(k).is_some_and(serde_json::Value::is_null);
    let body = if is_null("output") || is_null("conversation_retention_days") {
        let mut b = body.clone();
        if let Some(o) = b.as_object_mut() {
            o.retain(|k, v| !(v.is_null() && (k == "output" || k == "conversation_retention_days")));
        }
        stripped = b;
        &stripped
    } else {
        body
    };
    validate(SchemaKind::ManifestChannelInstance, body).map_err(|e| schema_error_as("invalid_channel_instance", &e))?;
    let body_id = body["id"].as_str().ok_or_else(|| missing("id"))?;
    if body_id != url_id {
        return Err(name_mismatch("id"));
    }
    let type_ = body["type"].as_str().ok_or_else(|| missing("type"))?.to_string();
    // `config` is optional (migration-free: stored as `{}` when absent).
    let config = body
        .get("config")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let ceiling_role = body["ceiling_role"].as_str().map(str::to_string);
    let verification_credential = non_blank(body["verification_credential"].as_str());
    let verification_namespace = non_blank(body["verification_namespace"].as_str());
    let oidc = body.get("oidc").cloned();
    let system_prompt = body["system_prompt"].as_str().map(str::to_string);
    if let Some(problem) = system_prompt.as_deref().and_then(system_prompt_problem) {
        return Err(AdminError::bad_request("invalid_channel_instance", problem).with_field("system_prompt"));
    }
    // The schema enum guarantees one of the two known values when present.
    let group_policy = body["group_policy"]
        .as_str()
        .and_then(|v| GroupPolicy::from_db_str(v).ok());
    // Absent = `{}` = every default. The schema checks the keys and enums; `reply_default <= reply_max` (by exposure rank) is
    // checked here.
    let output = match body.get("output") {
        None => OutputSettings::default(),
        Some(v) => OutputSettings::from_request(v)
            .map_err(|_| AdminError::bad_request("invalid_channel_instance", "the `output` settings are not valid (reply_default must not exceed reply_max)").with_field("output"))?,
    };
    // Schema-checked integer in `0..=3650`; absent = NULL = the deployment default (a PUT replaces the whole instance, as for every other field).
    let conversation_retention_days = body["conversation_retention_days"].as_i64().and_then(|n| i32::try_from(n).ok());
    Ok((
        type_,
        config,
        ceiling_role,
        verification_credential,
        verification_namespace,
        oidc,
        system_prompt,
        group_policy,
        output,
        conversation_retention_days,
    ))
}

/// One audit row when a PUT changes an instance's `output` (`verb = 'admin'`, resource `channel_instance:<id>:output`), compared
/// by the values with every default applied. A failed audit write is logged but does not undo the already applied write.
async fn audit_output(state: &AdminState, admin: PrincipalId, id: &str, old: &OutputSettings, new: &OutputSettings) {
    let describe = |o: &OutputSettings| {
        format!(
            "reply_max={:?} reply_default={:?} tool_activity_max={:?} detail_in_groups={} thinking_max={:?} thinking_in_groups={} activity_detail={} activity_members={}",
            o.reply_max, o.reply_default, o.tool_activity_max, o.detail_in_groups, o.thinking_max, o.thinking_in_groups, o.activity_detail, o.activity_members
        )
        .to_lowercase()
    };
    let (old_s, new_s) = (describe(old), describe(new));
    tracing::info!(admin = %admin.0, kind = "channel_instance", name = %id, old = %old_s, new = %new_s, "admin channel instance output changed");
    let resource = format!("channel_instance:{id}:output");
    let reason = format!("output: {old_s} -> {new_s}");
    if let Err(e) =
        kubeclaw_store::audit::insert_audit(&state.pool, admin.0, "admin", &resource, "allow", &reason, Some("admin")).await
    {
        tracing::error!(error = %e, resource = %resource, "writing an admin output audit row failed");
    }
}

/// One audit row when a PUT changes an instance's `group_policy` (`verb = 'admin'`). A failed audit write is logged but does
/// not undo the already applied write.
async fn audit_group_policy(
    state: &AdminState,
    admin: PrincipalId,
    id: &str,
    old: GroupPolicy,
    new: GroupPolicy,
) {
    tracing::info!(
        admin = %admin.0, kind = "channel_instance", name = %id,
        old = old.as_db_str(), new = new.as_db_str(),
        "admin channel instance group_policy changed"
    );
    let resource = format!("channel_instance:{id}:group_policy");
    let reason = format!("group_policy={}->{}", old.as_db_str(), new.as_db_str());
    if let Err(e) = kubeclaw_store::audit::insert_audit(
        &state.pool,
        admin.0,
        "admin",
        &resource,
        "allow",
        &reason,
        Some("admin"),
    )
    .await
    {
        tracing::error!(error = %e, resource = %resource, "writing an admin group_policy audit row failed");
    }
}

/// One audit row when a PUT changes an instance's `conversation_retention_days` (`verb = 'admin'`, resource
/// `channel_instance:<id>:conversation_retention`, reason `old -> new` with `default` for NULL). A failed audit write is logged but
/// does not undo the already applied write.
async fn audit_conversation_retention(state: &AdminState, admin: PrincipalId, id: &str, old: Option<i32>, new: Option<i32>) {
    let show = |d: Option<i32>| d.map_or_else(|| "default".to_string(), |n| n.to_string());
    let (old_s, new_s) = (show(old), show(new));
    tracing::info!(admin = %admin.0, kind = "channel_instance", name = %id, old = %old_s, new = %new_s, "admin channel instance conversation retention changed");
    let resource = format!("channel_instance:{id}:conversation_retention");
    let reason = format!("conversation_retention_days: {old_s} -> {new_s}");
    if let Err(e) =
        kubeclaw_store::audit::insert_audit(&state.pool, admin.0, "admin", &resource, "allow", &reason, Some("admin")).await
    {
        tracing::error!(error = %e, resource = %resource, "writing an admin conversation retention audit row failed");
    }
}

/// Checks an instance `oidc` override beyond the schema: `jwks_url` must be an
/// http(s) URL with a host (the coordinator fetches it itself, so `file:`,
/// `data:` and the like are refused), and `audience` must not be the admin OIDC
/// audience (that would make this channel's tokens admin logins).
fn validate_oidc_override(
    oidc: &serde_json::Value,
    admin_audience: Option<&str>,
) -> Result<(), String> {
    let url = oidc["jwks_url"].as_str().unwrap_or_default();
    match reqwest::Url::parse(url) {
        Ok(u) if matches!(u.scheme(), "http" | "https") && u.host_str().is_some() => {}
        _ => return Err("oidc.jwks_url must be an http or https URL with a host".to_string()),
    }
    if admin_audience.is_some() && oidc["audience"].as_str() == admin_audience {
        return Err(
            "oidc.audience must differ from the admin OIDC audience (KUBECLAW_ADMIN_OIDC_AUDIENCE)"
                .to_string(),
        );
    }
    Ok(())
}

/// The grant that guards a channel instance's `oidc` override on top of `admin:channel_instances`: an override picks which identity
/// provider's tokens are accepted for the instance, so whoever sets one decides who can sign in.
const GRANT_ROLES: &str = "admin:roles";

/// Setting, changing or clearing an instance's `oidc` override needs `admin admin:roles`. It applies when the body carries an
/// override, and when the stored instance has one (a PUT that omits `oidc` clears it, and a DELETE removes it). The check is
/// skipped only when neither side has an override, so an instance without one is managed with `admin:channel_instances` alone.
/// Returns the stored override the decision rested on; the write hands it back to the store, which checks it again under the
/// instance lock, so a change between this read and the write is refused instead of skipping the guard.
async fn require_roles_for_oidc_override(
    state: &AdminState,
    actor: PrincipalId,
    id: &str,
    body_has_override: bool,
    action: &'static str,
) -> Result<registry::OidcExpectation, AdminError> {
    let stored = registry::channel_instance_oidc(&state.pool, id).await.map_err(|_| AdminError::internal())?;
    let expected = registry::OidcExpectation::Stored(stored.clone());
    if !body_has_override && stored.is_none() {
        return Ok(expected);
    }
    match require_admin_grant(state.policy.as_ref(), actor, GRANT_ROLES, Verb::Admin).await {
        Ok(()) => Ok(expected),
        Err(e) if e.status == StatusCode::FORBIDDEN => {
            let missing = super::escalation::NotDominated { missing_grant: "admin admin:roles".to_string() };
            super::escalation::log_refusal(&state.pool, actor, "channel_instance", id, action, &missing).await;
            let mut err = AdminError::forbidden_because(
                "escalation_refused",
                "setting, changing or clearing a channel instance's OIDC override requires the `admin admin:roles` permission",
            );
            err.required_permission = Some(GRANT_ROLES.to_string());
            err.required_verb = Some("admin".to_string());
            Err(err)
        }
        Err(e) => Err(e),
    }
}

/// The stored override changed between the roles-grant decision and the write: refused, never applied unguarded.
fn oidc_override_changed() -> AdminError {
    AdminError::conflict(
        "oidc_override_changed",
        "the channel instance's OIDC override changed while this request was processed; read it again and retry",
    )
}

/// One audit row when a PUT or DELETE sets, changes or clears an instance's `oidc` override or purges group memberships because of
/// it (`verb = 'admin'`, resource `channel_instance:<id>:oidc_override`). A failed audit write is logged but does not undo the write.
async fn audit_oidc_override(
    state: &AdminState,
    admin: PrincipalId,
    id: &str,
    previous: Option<&serde_json::Value>,
    new: Option<&serde_json::Value>,
    purged: u64,
) {
    if previous == new && purged == 0 {
        return;
    }
    let reason = match new {
        Some(n) => {
            let groups = n.get("groups").and_then(serde_json::Value::as_bool) == Some(true);
            format!("oidc override set: groups={groups}, purged {purged} group memberships")
        }
        None => format!("oidc override cleared: purged {purged} group memberships"),
    };
    tracing::info!(admin = %admin.0, kind = "channel_instance", name = %id, purged, "admin channel instance oidc override changed");
    let resource = format!("channel_instance:{id}:oidc_override");
    if let Err(e) =
        kubeclaw_store::audit::insert_audit(&state.pool, admin.0, "admin", &resource, "allow", &reason, Some("admin")).await
    {
        tracing::error!(error = %e, resource = %resource, "writing an admin oidc override audit row failed");
    }
}

/// The issuer rules for an override (shape, install issuers, other instances' overrides), as a 400 `invalid_oidc` on `oidc.issuer`.
/// The same instance re-sending its own issuer is allowed: its own row is left out of the comparison.
async fn check_override_issuer(state: &AdminState, id: &str, oidc: &serde_json::Value) -> Result<(), AdminError> {
    let issuer = oidc["issuer"].as_str().unwrap_or_default();
    let others = registry::other_override_issuers(&state.pool, id).await.map_err(|_| AdminError::internal())?;
    match crate::oidc_issuer::override_issuer_problem(issuer, &state.reserved_oidc_issuers, &others) {
        None => Ok(()),
        Some(problem) => {
            crate::oidc_issuer::record_refused(&problem, "put");
            Err(AdminError::bad_request("invalid_oidc", problem.text()).with_field("oidc.issuer"))
        }
    }
}

/// `Some(s)` iff `s` is non-empty once leading/trailing whitespace is
/// stripped; a present-but-whitespace-only value counts as absent. A
/// non-blank value is returned verbatim, untrimmed -- only the
/// all-whitespace case is special-cased, so a real value's own leading/
/// trailing characters are never silently altered. See
/// `validate_put_body`'s doc comment for why.
fn non_blank(s: Option<&str>) -> Option<String> {
    s.filter(|s| !s.trim().is_empty()).map(str::to_string)
}

/// The typed conflict `put_channel_instance` attached to `e`, if any.
fn put_conflict(e: &anyhow::Error) -> Option<PutInstanceConflict> {
    e.downcast_ref::<PutInstanceConflict>().copied()
}

/// The stored instance (as GET returns it); on create and on rotation also the one-time `credential`, which is never stored in
/// the clear and never returned again.
async fn stored_with_credential(
    state: &AdminState,
    id: &str,
    credential: Option<String>,
    warn_unbound: bool,
    extra_warnings: &[&str],
) -> Result<serde_json::Value, AdminError> {
    let instance = registry::get_channel_instance(&state.pool, id)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(AdminError::internal)?;
    let mut body = serde_json::to_value(&instance).map_err(|_| AdminError::internal())?;
    // Every key of the view is always present: `credential` is `null` unless this call minted one, `warnings` is `[]` when none.
    if let Some(obj) = body.as_object_mut() {
        obj.insert("credential".to_string(), serde_json::json!(credential));
        obj.insert("warnings".to_string(), serde_json::json!(Vec::<&str>::new()));
    }
    // A channel instance with no role bound to it has an empty ceiling: every one of its users gets no tools.
    // Only the PUT asks for this; GET and rotate return the plain stored shape.
    // The warning is advisory and runs AFTER the write: if this query fails, log it and answer without warnings. A 500 here
    // would lose the one-time credential of a create that already succeeded.
    if warn_unbound {
        let mut warnings: Vec<&str> = extra_warnings.to_vec();
        match rbac::channel_instance_has_binding(&state.pool, id).await {
            Ok(false) => {
                warnings.push("no role is bound to this channel instance: its users get no tools")
            }
            Ok(true) => {}
            Err(e) => {
                tracing::warn!(instance = %id, error = %e, "could not check role bindings for the unbound-instance warning");
            }
        }
        if instance.group_policy == GroupPolicy::Members {
            warnings.push(MEMBERS_WARNING);
        }
        if instance.output.tool_activity_max == ToolLevel::Detail && instance.output.detail_in_groups {
            warnings.push(OUTPUT_DETAIL_GROUPS_WARNING);
        }
        if instance.output.thinking_max == kubeclaw_store::ThinkingLevel::Stream && instance.output.thinking_in_groups {
            warnings.push(OUTPUT_THINKING_GROUPS_WARNING);
        }
        if instance.output.activity_members {
            let roster_accepted = match kubeclaw_store::channel_verification(&state.pool, id).await {
                Ok(v) => v == kubeclaw_store::Verification::AdapterAttested && instance.group_policy == GroupPolicy::Members,
                Err(e) => {
                    tracing::warn!(instance = %id, error = %e, "could not read the verification scheme for the activity_members warning");
                    false
                }
            };
            if !roster_accepted {
                warnings.push(ACTIVITY_MEMBERS_UNUSED_WARNING);
            }
        }
        if let Some(obj) = body.as_object_mut() {
            obj.insert("warnings".to_string(), serde_json::json!(warnings));
        }
    }
    Ok(body)
}

/// The system channel of the agent-run API: only an edit of the EXISTING `kubeclaw-api` with type `api` is allowed. Creating it, or
/// another instance of type `api`, is refused; a type change of the existing one is the generic 409 of the PUT.
async fn refuse_reserved_channel(state: &AdminState, id: &str, type_: &str) -> Result<(), AdminError> {
    let reserved = if id == registry::API_CHANNEL_INSTANCE {
        registry::get_channel_instance(&state.pool, id).await.map_err(|_| AdminError::internal())?.is_none()
    } else {
        type_ == registry::API_CHANNEL_TYPE
    };
    if reserved {
        return Err(super::registry_routes::reserved_channel("the channel instance cannot be created"));
    }
    Ok(())
}

pub async fn put_channel_instance_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<serde_json::Value>,
) -> Result<Response, AdminError> {
    let (
        type_,
        config,
        ceiling_role,
        verification_credential,
        verification_namespace,
        oidc,
        system_prompt,
        group_policy,
        output,
        conversation_retention_days,
    ) = validate_put_body(&id, &body)?;
    let expected_oidc =
        require_roles_for_oidc_override(&state, principal, &id, oidc.is_some(), "put_channel_instance_oidc").await?;
    refuse_reserved_channel(&state, &id, &type_).await?;
    if let Some(oidc) = &oidc {
        validate_oidc_override(oidc, state.admin_oidc_audience.as_deref())
            .map_err(|msg| AdminError::bad_request("invalid_oidc", msg).with_field("oidc"))?;
        check_override_issuer(&state, &id, oidc).await?;
    }

    // The override must name an existing role. Checked here (not left to
    // the FK) so the refusal is a clear 400, and a lookup failure fails
    // closed as a 500.
    if let Some(role) = &ceiling_role {
        match rbac::get_role(&state.pool, role).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(AdminError::bad_request(
                    "unknown_role",
                    "`ceiling_role` names no role",
                )
                .with_field("ceiling_role"))
            }
            Err(_) => return Err(AdminError::internal()),
        }
    }

    // V15: whenever this instance's TYPE declares signed_webhook
    // verification, both new fields are mandatory -- the schema cannot
    // express this cross-table rule (it would need a join against
    // channel_manifest), so it is checked here, against whichever manifest
    // is actually live right now. An unknown type falls through this check
    // (manifest is None) and is instead caught below by `is_unknown_type`.
    let manifest = registry::get_channel(&state.pool, &type_)
        .await
        .map_err(|_| AdminError::internal())?;
    if let Some(manifest) = &manifest {
        check_verifier_configured(
            &manifest.verification,
            oidc.is_some(),
            &state.channel_verifiers,
        )
        .map_err(|msg| {
            AdminError::bad_request("verifier_not_configured", msg).with_field("verification")
        })?;
        if group_policy == Some(GroupPolicy::Members) && manifest.verification != "adapter_attested" {
            return Err(AdminError::bad_request(
                "group_policy_not_applicable",
                "group_policy applies only to adapter_attested channel types",
            )
            .with_field("group_policy"));
        }
        if manifest.verification == "signed_webhook"
            && (verification_credential.is_none() || verification_namespace.is_none())
        {
            // `verification_credential` is a catalog entry id, not the
            // signing secret itself (the secret never reaches the
            // coordinator at all -- the broker is its only holder), so
            // logging it is safe; Debug-escaped to match this crate's
            // refusal-logging convention (`channel_token_routes.rs`).
            tracing::info!(
                admin = %principal.0, kind = "channel_instance", name = %id, channel_type = %type_,
                verification_credential = ?verification_credential,
                verification_namespace = ?verification_namespace,
                "admin registry put refused: channel type uses signed_webhook verification; \
                 both verification_credential and verification_namespace are required"
            );
            return Err(AdminError::bad_request(
                "verification_required",
                "channel type uses signed_webhook verification; both verification_credential and verification_namespace are required",
            )
            .with_field("verification_credential"));
        }
    }

    let new_policy = group_policy.unwrap_or(GroupPolicy::DmOnly);
    match registry::put_channel_instance_expecting(
        &state.pool,
        &id,
        &type_,
        &config,
        ceiling_role.as_deref(),
        verification_credential.as_deref(),
        verification_namespace.as_deref(),
        oidc.as_ref(),
        system_prompt.as_deref(),
        new_policy,
        &output,
        conversation_retention_days,
        &expected_oidc,
    )
    .await
    {
        Ok(ChannelInstancePutOutcome::Created { credential, purged_group_memberships }) => {
            audit_oidc_override(&state, principal, &id, None, oidc.as_ref(), purged_group_memberships).await;
            if output != OutputSettings::default() {
                audit_output(&state, principal, &id, &OutputSettings::default(), &output).await;
            }
            if new_policy != GroupPolicy::DmOnly {
                audit_group_policy(&state, principal, &id, GroupPolicy::DmOnly, new_policy).await;
            }
            if conversation_retention_days.is_some() {
                audit_conversation_retention(&state, principal, &id, None, conversation_retention_days).await;
            }
            tracing::info!(
                admin = %principal.0, kind = "channel_instance", name = %id, action = "put",
                outcome = "created", channel_type = %type_,
                system_prompt_bytes = system_prompt.as_deref().map_or(0, str::len),
                "admin registry put -- credential minted, never logged"
            );
            Ok((
                StatusCode::CREATED,
                Json(stored_with_credential(&state, &id, Some(credential), true, &[]).await?),
            )
                .into_response())
        }
        Ok(ChannelInstancePutOutcome::Updated {
            previous_group_policy,
            previous_output,
            previous_conversation_retention_days,
            previous_oidc,
            purged_group_memberships,
        }) => {
            audit_oidc_override(&state, principal, &id, previous_oidc.as_ref(), oidc.as_ref(), purged_group_memberships).await;
            // A PUT is a full replace: omitting `output` resets non-default stored settings to the (most exposing) defaults.
            let omitted = body.get("output").is_none_or(serde_json::Value::is_null);
            let mut reset_warning: Vec<&str> =
                if omitted && previous_output != OutputSettings::default() { vec![OUTPUT_RESET_WARNING] } else { vec![] };
            if conversation_retention_days.is_none() && previous_conversation_retention_days.is_some() {
                reset_warning.push(RETENTION_RESET_WARNING);
            }
            if output != previous_output {
                audit_output(&state, principal, &id, &previous_output, &output).await;
            }
            if new_policy != previous_group_policy {
                audit_group_policy(&state, principal, &id, previous_group_policy, new_policy).await;
            }
            if conversation_retention_days != previous_conversation_retention_days {
                audit_conversation_retention(&state, principal, &id, previous_conversation_retention_days, conversation_retention_days).await;
            }
            tracing::info!(
                admin = %principal.0, kind = "channel_instance", name = %id, action = "put",
                outcome = "updated", channel_type = %type_,
                system_prompt_bytes = system_prompt.as_deref().map_or(0, str::len),
                "admin registry put"
            );
            Ok((
                StatusCode::OK,
                Json(stored_with_credential(&state, &id, None, true, &reset_warning).await?),
            )
                .into_response())
        }
        Err(e) if e.downcast_ref::<registry::OidcOverrideChanged>().is_some() => Err(oidc_override_changed()),
        Err(e) if e.downcast_ref::<TypeChanged>().is_some() => Err(AdminError::conflict(
            "type_immutable",
            "cannot change an existing channel instance's type",
        )
        .with_field("type")),
        Err(e) if put_conflict(&e) == Some(PutInstanceConflict::UnknownChannelType) => Err(AdminError::bad_request(
            "unknown_channel_type",
            "`type` is not a registered channel type",
        )
        .with_field("type")),
        Err(e) if put_conflict(&e) == Some(PutInstanceConflict::VerificationCredentialInUse) => {
            tracing::info!(
                admin = %principal.0, kind = "channel_instance", name = %id, channel_type = %type_,
                verification_credential = ?verification_credential,
                "admin registry put refused: verification_credential is already bound to a \
                 different channel instance"
            );
            Err(AdminError::conflict(
                "verification_credential_in_use",
                "verification_credential is already bound to a different channel instance",
            )
            .with_field("verification_credential"))
        }
        Err(_) => Err(AdminError::internal()),
    }
}

pub async fn get_channel_instance_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<ChannelInstance>, AdminError> {
    registry::get_channel_instance(&state.pool, &id)
        .await
        .map_err(|_| AdminError::internal())?
        .map(Json)
        .ok_or_else(|| AdminError::not_found("no such channel instance"))
}

pub async fn list_channel_instances_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<ChannelInstance>>, AdminError> {
    let page = q.page().resolve()?;
    let instances = registry::list_channel_instances(&state.pool)
        .await
        .map_err(|_| AdminError::internal())?;
    Ok(Json(Page::from_all(instances, &page, |i| {
        vec![i.id.clone()]
    })))
}

/// A4-shaped mapping (same pattern as `registry_routes::delete_channel_route`'s
/// R7 handling of `InUse`): `ScheduleInUse` -> 409, row untouched. The
/// instance's `type` is read before the delete purely so the audit log line
/// below can carry it -- `delete_channel_instance` itself returns only
/// `bool`/`ScheduleInUse`, never the type, and it's gone once the row is.
pub async fn delete_channel_instance_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let expected_oidc =
        require_roles_for_oidc_override(&state, principal, &id, false, "delete_channel_instance_oidc").await?;
    let previous_oidc = match &expected_oidc {
        registry::OidcExpectation::Stored(v) => v.clone(),
        registry::OidcExpectation::Any => None,
    };
    let type_for_log = registry::get_channel_instance(&state.pool, &id)
        .await
        .map_err(|_| AdminError::internal())?
        .map(|inst| inst.type_)
        .unwrap_or_default();

    match registry::delete_channel_instance_expecting(&state.pool, &id, &expected_oidc).await {
        Ok((true, purged)) => {
            audit_oidc_override(&state, principal, &id, previous_oidc.as_ref(), None, purged).await;
            // Only after the delete commits: a deleted instance's live
            // session(s), if any, must be forced to reconnect (and then
            // fail verification -- the row is gone) rather than keep
            // working indefinitely. `new_hash: None` -- there is no "new
            // credential" for a delete, so `revoke` always ends whatever is
            // live (`ConnectionRegistry::revoke`'s own doc comment).
            state.connections.revoke(&id, None, "instance_deleted");
            tracing::info!(
                admin = %principal.0, kind = "channel_instance", name = %id, action = "delete",
                channel_type = %type_for_log,
                "admin registry delete"
            );
            Ok(StatusCode::NO_CONTENT)
        }
        // Repeating a delete (or deleting an id that never existed: the two cannot be told apart) is `204` too.
        Ok((false, _)) => {
            super::strict::log_absent_delete("DELETE /admin/channel-instances/:id", &id);
            Ok(StatusCode::NO_CONTENT)
        }
        Err(e) if e.downcast_ref::<registry::OidcOverrideChanged>().is_some() => Err(oidc_override_changed()),
        Err(e) if e.downcast_ref::<ScheduleInUse>().is_some() => Err(AdminError::conflict(
            "in_use",
            "the channel instance still has schedules; cancel them first",
        )),
        Err(_) => Err(AdminError::internal()),
    }
}

/// `POST /admin/channel-instances/:id/credential` (A4): mints and returns a
/// new credential once; the old one is invalid immediately both for a new
/// connect (`rotate_channel_instance_credential` overwrites the stored
/// hash) AND for whatever is already connected (W2, review follow-up:
/// `state.connections.revoke` ends that session, forcing a reconnect that
/// re-verifies against the new hash). Reads the instance's `type` first,
/// same reason as the delete route above -- purely to put it on the audit
/// log line, never on the response.
pub async fn rotate_channel_instance_credential_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<Json<serde_json::Value>, AdminError> {
    if id == registry::API_CHANNEL_INSTANCE {
        return Err(super::registry_routes::reserved_channel("no credential can be issued"));
    }
    let type_for_log = registry::get_channel_instance(&state.pool, &id)
        .await
        .map_err(|_| AdminError::internal())?
        .map(|inst| inst.type_)
        .unwrap_or_default();

    let rotated = registry::rotate_channel_instance_credential(&state.pool, &id)
        .await
        .map_err(|_| AdminError::internal())?;
    match rotated {
        Some(credential) => {
            // Only after the new hash commits (A4: "the old one is invalid
            // immediately") -- a live session that authenticated with the
            // old credential must be forced to reconnect and re-verify,
            // never left running on it indefinitely. (W2 fix round 1,
            // review follow-up): keyed on the NEW credential's own hash,
            // not a pre-write token snapshot -- see
            // `ConnectionRegistry::revoke`'s doc comment for the race that
            // closed.
            let new_hash = registry::hash_credential(&credential);
            state
                .connections
                .revoke(&id, Some(&new_hash), "credential_rotated");
            tracing::info!(
                admin = %principal.0, kind = "channel_instance", name = %id, action = "rotate_credential",
                channel_type = %type_for_log,
                "admin registry rotate -- credential minted, never logged"
            );
            Ok(Json(
                stored_with_credential(&state, &id, Some(credential), false, &[]).await?,
            ))
        }
        None => Err(AdminError::not_found("no such channel instance")),
    }
}

/// The declarations of these routes (the document is the published schema `manifest-channel-instance.schema.json`; `config` stays open).
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const PUT: &[&str] = &[
        "invalid_channel_instance",
        "name_mismatch",
        "invalid_oidc",
        "verifier_not_configured",
        "unknown_channel_type",
        "type_immutable",
        "verification_credential_in_use",
        "reserved_channel",
        "missing_field",
        "unknown_role",
        "group_policy_not_applicable",
        "verification_required",
        "escalation_refused",
        "oidc_override_changed",
    ];
    vec![
        doc("GET", "/admin/channel-instances", "List channel instances, ordered by id.", "channel-instances")
            .paged()
            .ok(200, page(r("ChannelInstance"))),
        doc("PUT", "/admin/channel-instances/:id", "Create or replace a channel instance (201 created with its credential shown once, 200 replaced).", "channel-instances")
            .body(r("ChannelInstanceManifest"))
            .ok(201, r("ChannelInstancePut"))
            .ok(200, r("ChannelInstancePut"))
            .errors(PUT),
        doc("GET", "/admin/channel-instances/:id", "One channel instance.", "channel-instances").ok(200, r("ChannelInstance")),
        doc("DELETE", "/admin/channel-instances/:id", "Delete a channel instance (repeatable; refused while a schedule uses it).", "channel-instances")
            .no_content(204)
            .errors(&["in_use", "reserved_channel", "escalation_refused", "oidc_override_changed"]),
        doc("POST", "/admin/channel-instances/:id/credential", "Rotate an instance's credential (shown once).", "channel-instances")
            .ok(200, r("ChannelInstancePut"))
            .errors(&["reserved_channel"]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verifiers(oidc: bool, matrix: bool, signed_webhook: bool) -> ChannelVerifiers {
        ChannelVerifiers {
            oidc,
            matrix,
            signed_webhook,
        }
    }

    /// #61 decision table: scheme x override present x verifier present.
    #[test]
    fn verifier_check_decision_table() {
        let none = verifiers(false, false, false);
        let all = ChannelVerifiers::all_for_tests();
        for scheme in ["oidc_jwt", "matrix_event", "signed_webhook"] {
            assert!(
                check_verifier_configured(scheme, false, &all).is_ok(),
                "{scheme} with verifier"
            );
            assert!(
                check_verifier_configured(scheme, false, &none).is_err(),
                "{scheme} without"
            );
        }
        // An oidc override satisfies oidc_jwt only.
        assert!(check_verifier_configured("oidc_jwt", true, &none).is_ok());
        assert!(check_verifier_configured("matrix_event", true, &none).is_err());
        assert!(check_verifier_configured("signed_webhook", true, &none).is_err());
        // Each scheme looks at its own verifier only.
        assert!(
            check_verifier_configured("oidc_jwt", false, &verifiers(false, true, true)).is_err()
        );
        assert!(
            check_verifier_configured("matrix_event", false, &verifiers(true, false, true))
                .is_err()
        );
        assert!(
            check_verifier_configured("signed_webhook", false, &verifiers(true, true, false))
                .is_err()
        );
        // Schemes with no verifier dependency are never refused.
        for scheme in ["none", "adapter_attested"] {
            assert!(
                check_verifier_configured(scheme, false, &none).is_ok(),
                "{scheme}"
            );
        }
    }

    #[test]
    fn from_settings_marks_each_absent_input_as_an_absent_verifier() {
        let s = Some("x");
        assert_eq!(
            ChannelVerifiers::from_settings(s, s, s, s, s),
            ChannelVerifiers::all_for_tests()
        );
        assert_eq!(
            ChannelVerifiers::from_settings(None, None, None, None, None),
            verifiers(false, false, false)
        );
        // OIDC needs all three of its inputs.
        assert!(!ChannelVerifiers::from_settings(None, s, s, s, s).oidc);
        assert!(!ChannelVerifiers::from_settings(s, None, s, s, s).oidc);
        assert!(!ChannelVerifiers::from_settings(s, s, None, s, s).oidc);
        assert!(ChannelVerifiers::from_settings(s, s, s, None, None).oidc);
        // Matrix and signed_webhook each depend on their own URL only.
        assert_eq!(
            ChannelVerifiers::from_settings(s, s, s, None, s),
            verifiers(true, false, true)
        );
        assert_eq!(
            ChannelVerifiers::from_settings(s, s, s, s, None),
            verifiers(true, true, false)
        );
    }

    #[test]
    fn verifier_error_message_names_the_variables() {
        let none = verifiers(false, false, false);
        let m = check_verifier_configured("oidc_jwt", false, &none).unwrap_err();
        for v in [
            "KUBECLAW_OIDC_ISSUER",
            "KUBECLAW_OIDC_AUDIENCE",
            "KUBECLAW_BROKER_OIDC_JWKS_URL",
            "override",
        ] {
            assert!(m.contains(v), "{m}");
        }
        let m = check_verifier_configured("matrix_event", false, &none).unwrap_err();
        assert!(m.contains("KUBECLAW_BROKER_MATRIX_VERIFY_URL"), "{m}");
        let m = check_verifier_configured("signed_webhook", false, &none).unwrap_err();
        assert!(m.contains("KUBECLAW_BROKER_VERIFY_BASE_URL"), "{m}");
    }

    #[test]
    fn startup_lines_report_configured_and_not_configured() {
        assert_eq!(
            ChannelVerifiers::all_for_tests().oidc_startup_line(),
            "channel OIDC verification: configured"
        );
        assert_eq!(
            verifiers(false, true, true).oidc_startup_line(),
            "channel OIDC verification: not configured (set KUBECLAW_OIDC_ISSUER, KUBECLAW_OIDC_AUDIENCE, KUBECLAW_BROKER_OIDC_JWKS_URL)"
        );
        let l = verifiers(true, false, true).other_startup_lines();
        assert!(
            l[0].contains("not configured") && l[0].contains("KUBECLAW_BROKER_MATRIX_VERIFY_URL"),
            "{l:?}"
        );
        assert!(
            l[1].ends_with("configured") && !l[1].contains("not"),
            "{l:?}"
        );
    }

    #[test]
    fn put_conflict_reads_the_typed_payload_even_under_context() {
        for c in [
            PutInstanceConflict::UnknownChannelType,
            PutInstanceConflict::VerificationCredentialInUse,
        ] {
            let e = anyhow::anyhow!("inner").context(c);
            assert_eq!(put_conflict(&e), Some(c));
        }
    }

    #[test]
    fn put_conflict_ignores_ordinary_and_sqlx_errors() {
        assert_eq!(put_conflict(&anyhow::anyhow!("boom")), None);
        assert_eq!(put_conflict(&anyhow::Error::new(sqlx::Error::PoolTimedOut)), None);
    }

    #[test]
    fn non_blank_treats_whitespace_only_as_absent_but_keeps_a_real_value_verbatim() {
        assert_eq!(non_blank(Some("  ")), None);
        assert_eq!(non_blank(Some("\t\n")), None);
        assert_eq!(non_blank(None), None);
        assert_eq!(non_blank(Some(" real-id ")), Some(" real-id ".to_string()));
    }
}
