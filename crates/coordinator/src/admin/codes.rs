//! The registry of every error code the admin listener answers (docs/specs/2026-12-06-v2-api-consistency.md convention 4): one stable
//! snake_case `code`, ONE HTTP status, a meaning, and the default `Retry-After` of a retryable refusal.
//!
//! Rules, pinned by tests:
//! - `AdminError::new` refuses (debug builds) a code that is not listed here or is listed with another status, so a handler cannot
//!   invent a code or answer a known one with a second status.
//! - Every string literal handed to an `AdminError` constructor in the source is a listed code (`tests::source_codes_are_registered`).
//! - Every `429` and every `503` carries `Retry-After`, except the codes of [`NOT_RETRYABLE`] (a refusal that repeating cannot cure).
//! - The error table of `docs/ADMIN-API.md` is exactly this registry (`tests/docs_error_codes.rs`).
//!
//! There are no patterns: a code built from an input name (`invalid_<parameter>`, `cannot_<action>_self`) is registered one by one, and
//! `tests::built_codes_are_registered` derives the names from the route table, the strict query structs and the user actions, and fails
//! listing every one that is missing.

/// One registered code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeSpec {
    pub code: &'static str,
    pub status: u16,
    pub meaning: &'static str,
    /// The default `Retry-After` in seconds; 0 = none.
    pub retry_after_secs: u32,
}

const fn c(code: &'static str, status: u16, meaning: &'static str) -> CodeSpec {
    CodeSpec {
        code,
        status,
        meaning,
        retry_after_secs: 0,
    }
}

const fn r(code: &'static str, status: u16, retry: u32, meaning: &'static str) -> CodeSpec {
    CodeSpec {
        code,
        status,
        meaning,
        retry_after_secs: retry,
    }
}

/// `503`s that repeating the request cannot cure (a missing component or configuration): no `Retry-After`.
pub const NOT_RETRYABLE: &[&str] = &["volumes_unavailable", "unavailable", "not_healthy"];

pub const CODES: &[CodeSpec] = &[
    // The envelope of the router (net-level failures and extractor rejections).
    c("not_found", 404, "no such resource or route"),
    c(
        "method_not_allowed",
        405,
        "the route does not take this method (`Allow` lists the methods)",
    ),
    c(
        "request_timeout",
        408,
        "the request did not complete within the 30 second limit",
    ),
    c(
        "body_too_large",
        413,
        "the request body is over the 2 MiB limit",
    ),
    c(
        "unsupported_media_type",
        415,
        "the request body has a media type the route does not read",
    ),
    c("invalid_request", 400, "the request is malformed"),
    c(
        "not_owner",
        421,
        "the request names another coordinator instance than this one",
    ),
    c(
        "not_supported",
        501,
        "the policy engine of this installation cannot answer a dry run (`POST /admin/authz/check`, effective permissions on a channel)",
    ),
    c(
        "internal_error",
        500,
        "server side failure; the cause is in the coordinator log",
    ),
    // The net under the handlers: the answer for an error status a layer or a route produced without the envelope.
    c(
        "unexpected_conflict",
        409,
        "a layer answered 409 without a code of its own",
    ),
    r(
        "rate_limited",
        429,
        5,
        "a layer answered 429 without a code of its own",
    ),
    c(
        "bad_gateway",
        502,
        "an upstream service answered badly (net-level; no route produces it today)",
    ),
    r(
        "service_unavailable",
        503,
        5,
        "a layer answered 503 without a code of its own",
    ),
    c(
        "gateway_timeout",
        504,
        "an upstream service did not answer in time (net-level; no route produces it today)",
    ),
    c(
        "not_healthy",
        503,
        "`GET /healthz`: a background loop of the coordinator has ended (`loops` names them); the kubelet restarts the pod",
    ),
    // Strict input.
    c(
        "unknown_parameter",
        400,
        "a query parameter the route does not take (`field` names it)",
    ),
    c(
        "duplicate_parameter",
        400,
        "a query parameter given more than once",
    ),
    c(
        "missing_parameter",
        400,
        "a required query parameter is absent",
    ),
    c(
        "unknown_field",
        400,
        "a body field the route does not take (`field` names it)",
    ),
    c("missing_field", 400, "a required body field is absent"),
    c("invalid_json", 400, "the body is not valid JSON"),
    c(
        "unexpected_body",
        400,
        "the route takes no request body and one was sent",
    ),
    c(
        "invalid_body",
        400,
        "the body has a field of the wrong type, or does not match the expected shape",
    ),
    c(
        "invalid_content_type",
        400,
        "the body needs `Content-Type: application/json`",
    ),
    c("invalid_query", 400, "the query string is not valid"),
    // Authentication and authorization.
    c(
        "unauthorized",
        401,
        "missing, unknown, expired or revoked credentials",
    ),
    c(
        "forbidden",
        403,
        "the caller lacks the grant (`required_permission`, `required_verb`)",
    ),
    c(
        "escalation_refused",
        403,
        "the change would give or confer more than the caller holds",
    ),
    c(
        "session_required",
        403,
        "the route needs an interactive login, not an API key",
    ),
    c(
        "wrong_password",
        403,
        "the current password given to `POST /v1/password` is not correct (counted by the login throttle)",
    ),
    c(
        "key_scope",
        403,
        "a tool-call key used outside `/v1/tool-calls`, or for a tool it does not name",
    ),
    c(
        "approval_owner_interactive_only",
        403,
        "the approval can only be decided by its owner in their own session (a channel session or the approval UI session), not by an API key, an operator or a delegate",
    ),
    c(
        "approvals_key_required",
        403,
        "the route needs an API key with the approvals flag (`/v1/approvals*` and `/v1/notice-grants*`)",
    ),
    c(
        "approvals_key_self_only",
        403,
        "an approvals key may only be created for its own user",
    ),
    c(
        "api_key_cannot_mint",
        403,
        "an API key cannot create API keys",
    ),
    c(
        "api_not_permitted",
        403,
        "the caller lacks `invoke api:agent_runs` or `invoke api:tool_calls`",
    ),
    c(
        "agent_not_available",
        403,
        "the agent profile is not available to the caller",
    ),
    c(
        "tool_not_available",
        403,
        "the tool is not available to the caller",
    ),
    c(
        "task_not_permitted",
        403,
        "the caller may not bind a tool call to that capability's tasks (`invoke task_call:<capability>`, and an integration user for another user's task)",
    ),
    c(
        "tool_grant_required",
        403,
        "the delegate lacks a grant the approval needs",
    ),
    c(
        "scope_not_held",
        403,
        "the grantor does not hold a scope it grants",
    ),
    r(
        "login_throttled",
        429,
        1,
        "too many failed logins for this user or address",
    ),
    c(
        "admin_oidc_disabled",
        501,
        "admin OIDC login is not enabled",
    ),
    // Per-route validation (400).
    c(
        "api_key_unsupported_user",
        400,
        "API keys are not available for this kind of user",
    ),
    c(
        "service_principal_refused",
        400,
        "a service principal cannot be used here",
    ),
    c(
        "invalid_cursor",
        400,
        "the cursor is not one this server issued for this list",
    ),
    c("invalid_limit", 400, "`limit` is outside its range"),
    c("invalid_id", 400, "an id is not a UUID"),
    c(
        "invalid_name",
        400,
        "a name does not match the naming rules",
    ),
    c("invalid_status", 400, "an unknown status"),
    c(
        "invalid_decision",
        400,
        "the decision is not `approve` or `deny`",
    ),
    c(
        "invalid_conversation",
        400,
        "the conversation filter is not valid",
    ),
    c(
        "invalid_capability",
        400,
        "the capability filter or path segment is not a capability name",
    ),
    c(
        "invalid_idempotency_key",
        400,
        "the `Idempotency-Key` header is not valid",
    ),
    c(
        "invalid_after_id",
        400,
        "`after_id` is not a valid audit id",
    ),
    c("invalid_expiry", 400, "the expiry is not valid"),
    c("invalid_tools", 400, "the tool scope is not valid"),
    c("invalid_manifest", 400, "the manifest does not validate"),
    c("invalid_volume", 400, "the volume class does not validate"),
    c("invalid_sandbox", 400, "the sandbox does not validate"),
    c(
        "invalid_rule",
        400,
        "the tool output rule does not validate",
    ),
    c(
        "invalid_agent_profile",
        400,
        "the agent profile does not validate",
    ),
    c("invalid_identity", 400, "the identity does not validate"),
    c("invalid_kind", 400, "an unknown secret or quota kind"),
    c(
        "invalid_external_ref",
        400,
        "the external reference is not valid",
    ),
    c("invalid_value", 400, "the secret value is not valid"),
    c("invalid_principal", 400, "the principal is not valid"),
    c("invalid_ttl", 400, "the TTL is outside its range"),
    c("invalid_verb", 400, "an unknown permission verb"),
    c("invalid_resource", 400, "an unknown admin resource"),
    c(
        "unknown_admin_resource",
        400,
        "a grant names an admin resource that does not exist",
    ),
    c("invalid_role_name", 400, "the role name is not valid"),
    c(
        "invalid_subject_kind",
        400,
        "the subject kind is not `user` or `group`",
    ),
    c("invalid_verdict", 400, "an unknown verdict"),
    c("invalid_reason", 400, "an unknown egress reason"),
    c(
        "invalid_entries",
        400,
        "the channel token entries are not valid",
    ),
    c(
        "no_allowed_entries",
        400,
        "the channel token has no allowed entries",
    ),
    c("unknown_scope", 400, "an unknown delegation scope"),
    c("no_scopes", 400, "a grant needs at least one scope"),
    c(
        "unknown_workload",
        400,
        "the workload is not a declared capability workload",
    ),
    c(
        "verifier_not_configured",
        400,
        "the channel needs an install-wide verifier this coordinator does not have",
    ),
    c(
        "group_policy_not_applicable",
        400,
        "the channel type has no group policy",
    ),
    c(
        "mandatory_guard_user_credentials",
        400,
        "a mandatory guard hook cannot use user credentials",
    ),
    c("invalid_active", 400, "the `active` filter is not a boolean"),
    c("invalid_all", 400, "the `all` parameter of a report is not a boolean"),
    c("invalid_approvals", 400, "`approvals` is not a boolean"),
    c("invalid_arguments", 400, "`arguments` does not validate for the tool"),
    c("invalid_attachments", 400, "`attachments` is not valid"),
    c("invalid_bound_task", 400, "`bound_task` is not valid"),
    c("invalid_days", 400, "`days` is outside its range"),
    c("invalid_deadline_secs", 400, "`deadline_secs` is outside its range"),
    c("invalid_grantor_qualifies", 400, "the `grantor_qualifies` filter is not a boolean"),
    c("invalid_include_cancelled", 400, "`include_cancelled` is not a boolean"),
    c("invalid_max_iterations", 400, "`max_iterations` is not an integer from 1 to 100 or is above the profile's limit"),
    c("invalid_needs_relink", 400, "the `needs_relink` filter is not a boolean"),
    c("invalid_unowned", 400, "the `unowned` filter is not a boolean"),
    c("invalid_operator", 400, "the `operator` filter is not a boolean"),
    c("invalid_profile", 400, "`profile` is not valid"),
    c("invalid_run", 400, "`run` is not an id"),
    c("invalid_task", 400, "`task` is not valid"),
    c("invalid_tool", 400, "`tool` is not valid"),
    c("invalid_turn_id", 400, "the turn id is not a UUID"),
    c("invalid_wait", 400, "`wait` is not an integer from 0 to 25"),
    c("cannot_approve_self", 409, "the caller is the target of `approve` and may not approve their own account"),
    c("cannot_disable_self", 409, "the caller is the target of `disable` and may not disable their own account"),
    c("cannot_enable_self", 409, "the caller is the target of `enable` and may not enable their own account"),
    c("cannot_erase_self", 409, "the caller is the target of `erase` and may not erase their own account"),
    // 404.
    c("activity_disabled", 404, "the activity feature is off"),
    c("agent_run_api_disabled", 404, "the agent runs API is off"),
    // 409.
    c("already_linked", 409, "the identity is already linked"),
    c(
        "api_key_name_taken",
        409,
        "the user already has a key with that name",
    ),
    c(
        "arguments_mismatch",
        409,
        "`arguments_sha256` does not match the pending arguments",
    ),
    c(
        "backend_cannot_store_keys",
        409,
        "the secret backend cannot store service keys",
    ),
    c("backend_read_only", 409, "the secret backend is read only"),
    c("binding_exists", 409, "the binding exists"),
    c(
        "conversation_already_owned",
        409,
        "the conversation already has an owner",
    ),
    c(
        "conversation_busy",
        409,
        "the conversation's turn slot could not be taken in time",
    ),
    c(
        "delegate_unavailable",
        409,
        "the delegate is disabled, erased or pending",
    ),
    c(
        "target_unavailable",
        409,
        "the target is disabled, erased or pending",
    ),
    c("external_name", 409, "the name is an external pointer"),
    c(
        "foreground_run",
        409,
        "the run belongs to its turn: cancel the turn instead",
    ),
    c("grant_exists", 409, "an identical grant exists"),
    c(
        "hold_changed",
        409,
        "a newer restore marker replaced the hold",
    ),
    c(
        "idempotency_key_used",
        409,
        "the idempotency key belongs to another request",
    ),
    c("in_use", 409, "something still refers to the resource"),
    c(
        "limit_reached",
        409,
        "the maximum number of agent profiles exists",
    ),
    c("managed_name", 409, "the name is a managed secret"),
    c("no_hold", 409, "no restore hold is on"),
    c("not_pending", 409, "the approval is no longer pending"),
    c(
        "orphans_changed",
        409,
        "the orphan set differs from the expected one",
    ),
    c("protected_role", 409, "the role is protected"),
    c(
        "raced_with_service",
        409,
        "a service claimed the secret meanwhile",
    ),
    c(
        "request_in_progress",
        409,
        "a start with the same key is still in progress",
    ),
    c("reserved_channel", 409, "the channel type is reserved"),
    c(
        "role_in_use",
        409,
        "a channel instance names the role as its ceiling",
    ),
    c("run_not_terminal", 409, "the run has not finished"),
    c(
        "secret_referenced",
        409,
        "something still refers to the secret",
    ),
    c("too_many_rules", 409, "the rule set is full"),
    c(
        "user_erased",
        409,
        "an erased user stays a disabled tombstone",
    ),
    c("user_not_disabled", 409, "the user is not disabled"),
    c("user_not_pending", 409, "the user is not pending"),
    c("user_pending", 409, "the user is pending approval"),
    c(
        "no_local_password",
        409,
        "the account has no local password to change (OIDC, service or anonymous principal)",
    ),
    c(
        "password_changed",
        409,
        "the password was changed while `POST /v1/password` was verifying the current one",
    ),
    c("volume_has_instances", 409, "instance rows still exist"),
    c(
        "volume_immutable",
        409,
        "an immutable field changes while instances exist",
    ),
    c("volume_in_use", 409, "a manifest names the volume class"),
    // 422.
    c("erase_not_allowed", 422, "the user may not be erased"),
    c(
        "invalid_registration_policy",
        422,
        "the registration policy does not validate",
    ),
    c(
        "owner_not_allowed",
        422,
        "the user may not own the conversation",
    ),
    c(
        "unpriced_models",
        422,
        "the budget names models without a price",
    ),
    c(
        "group_superuser_refused",
        409,
        "a group-bound role cannot hold `admin:*`",
    ),
    c(
        "anonymous_binding_refused",
        409,
        "the anonymous principal cannot be bound to a role",
    ),
    c(
        "invalid_permission",
        400,
        "a permission of the role does not validate",
    ),
    c("group_exists", 409, "the group exists"),
    c(
        "invalid_group_name",
        400,
        "the group name does not match the naming rules",
    ),
    c(
        "group_bound_by_roles",
        409,
        "a role is still bound to the group",
    ),
    c(
        "group_member_managed_by_idp",
        409,
        "the membership is written by identity-provider sync",
    ),
    c(
        "invalid_secret_mode",
        400,
        "exactly one of `secret` and `per_user` is required",
    ),
    c("invalid_url", 400, "the service URL is not valid"),
    c(
        "invalid_auth",
        400,
        "the service auth position is not valid",
    ),
    c("unknown_secret", 400, "the named secret does not exist"),
    c(
        "conflicting_parameters",
        400,
        "two query parameters exclude each other",
    ),
    c(
        "name_mismatch",
        400,
        "the URL name differs from the name in the body",
    ),
    c(
        "workload_taken",
        409,
        "the workload `(namespace, service_account)` is declared by another capability",
    ),
    c(
        "service_name_taken",
        409,
        "a service or credential with that name exists",
    ),
    c(
        "invalid_service_state",
        409,
        "the service is not in a state the action applies to",
    ),
    c(
        "service_principal_disabled",
        409,
        "the capability's service principal is disabled",
    ),
    c(
        "capability_has_workload",
        409,
        "the capability declares `workload`: its token comes from the exchange",
    ),
    c(
        "invalid_channel_instance",
        400,
        "the channel instance does not validate",
    ),
    c("invalid_oidc", 400, "the `oidc` override does not validate"),
    c("unknown_role", 400, "the named role does not exist"),
    c(
        "verification_required",
        400,
        "the channel type needs `verification_credential` and `verification_namespace`",
    ),
    c(
        "unknown_channel_type",
        400,
        "the channel type is not registered",
    ),
    c(
        "type_immutable",
        409,
        "the type of an existing channel instance cannot change",
    ),
    c(
        "verification_credential_in_use",
        409,
        "the verification credential is bound to another instance",
    ),
    c(
        "oidc_override_changed",
        409,
        "the channel instance's OIDC override changed while this request was processed; read it again and retry",
    ),
    c(
        "invalid_subject",
        400,
        "the subject names none or both of its alternatives, or does not exist as written",
    ),
    c("invalid_capacity", 400, "the quota capacity is not valid"),
    c("invalid_refill", 400, "the quota refill rate is not valid"),
    c("invalid_since", 400, "`since` is not an RFC 3339 timestamp"),
    c("invalid_until", 400, "`until` is not an RFC 3339 timestamp"),
    c(
        "same_user",
        400,
        "the delegate and the target are the same user",
    ),
    c(
        "grantor_is_delegate",
        400,
        "an operator cannot grant themselves access to another user's data",
    ),
    c("empty_reason", 400, "a grant needs a reason"),
    c(
        "delegate_is_integration",
        400,
        "an integration user cannot be a delegate",
    ),
    c(
        "expiry_in_past",
        400,
        "the grant expiry is not in the future",
    ),
    c(
        "expiry_too_long",
        400,
        "the grant lasts longer than this install allows",
    ),
    c("invalid_date", 400, "a date is not `YYYY-MM-DD`"),
    c("invalid_range", 400, "the range starts after it ends"),
    c(
        "range_too_long",
        400,
        "the date range is longer than 400 days",
    ),
    c("invalid_source", 400, "an unknown usage, egress event or task source"),
    c("invalid_group_by", 400, "an unknown `group_by`"),
    c("invalid_metric", 400, "an unknown budget metric"),
    c("invalid_period", 400, "an unknown budget period"),
    c(
        "username_taken",
        409,
        "the username exists (an erased user's tombstone keeps its name taken)",
    ),
    c(
        "anonymous_principal_protected",
        409,
        "the built-in anonymous principal cannot be changed this way",
    ),
    c(
        "last_admin_lockout",
        409,
        "it would remove the last active holder of `admin:*`",
    ),
    c(
        "invalid_username",
        400,
        "the username does not match the naming rules",
    ),
    c(
        "invalid_password",
        400,
        "the password is shorter than 12 characters or longer than 1024 bytes",
    ),
    c(
        "password_unchanged",
        400,
        "the new password equals the current one",
    ),
    // 429 and 503.
    r(
        "too_many_streams",
        429,
        5,
        "the stream cap of the process or the caller is reached",
    ),
    r("too_many_waiters", 429, 1, "the long-poll cap is reached"),
    r(
        "too_many_runs",
        429,
        5,
        "the caller has too many active runs",
    ),
    r("quota_exceeded", 429, 60, "a usage quota is exhausted"),
    r(
        "capacity_reached",
        429,
        10,
        "the deployment's capacity for runs is reached",
    ),
    r("export_limit", 429, 5, "the audit export cap is reached"),
    r(
        "start_busy",
        503,
        2,
        "every start slot stayed taken for the whole budget",
    ),
    r(
        "agent_run_api_unavailable",
        503,
        5,
        "the `kubeclaw-api` instance is missing",
    ),
    r("kubernetes_unavailable", 503, 5, "the PVC listing failed"),
    r(
        "owner_unavailable",
        503,
        2,
        "the coordinator that runs the turn could not be reached",
    ),
    r(
        "secret_store_unavailable",
        503,
        5,
        "the secret store cannot be reached",
    ),
    c(
        "volumes_unavailable",
        503,
        "this coordinator cannot list or delete PVCs (no RBAC component)",
    ),
    c(
        "unavailable",
        503,
        "the feature is not enabled on this listener",
    ),
    // 502.
    c("broker_refused", 502, "the secret broker refused the write"),
    c(
        "metadata_not_recorded",
        500,
        "the secret was stored but its metadata could not be recorded",
    ),
];

/// The registered status of `code`, or `None` for an unregistered one.
pub fn status_of(code: &str) -> Option<u16> {
    CODES.iter().find(|s| s.code == code).map(|s| s.status)
}

/// The default `Retry-After` of `code` (seconds), 0 when it has none.
pub fn default_retry_after(code: &str) -> u32 {
    CODES
        .iter()
        .find(|s| s.code == code)
        .map_or(0, |s| s.retry_after_secs)
}

/// Whether `(status, code)` agrees with the registry.
pub fn agrees(status: u16, code: &str) -> bool {
    status_of(code) == Some(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;
    use std::collections::BTreeMap;

    fn status_named(name: &str) -> u16 {
        match name {
            "BAD_REQUEST" => 400,
            "UNAUTHORIZED" => 401,
            "FORBIDDEN" => 403,
            "NOT_FOUND" => 404,
            "METHOD_NOT_ALLOWED" => 405,
            "REQUEST_TIMEOUT" => 408,
            "CONFLICT" => 409,
            "PAYLOAD_TOO_LARGE" => 413,
            "UNSUPPORTED_MEDIA_TYPE" => 415,
            "MISDIRECTED_REQUEST" => 421,
            "UNPROCESSABLE_ENTITY" => 422,
            "TOO_MANY_REQUESTS" => 429,
            "INTERNAL_SERVER_ERROR" => 500,
            "NOT_IMPLEMENTED" => 501,
            "BAD_GATEWAY" => 502,
            "SERVICE_UNAVAILABLE" => 503,
            other => panic!("status {other} is not known to the code scan; add it"),
        }
    }

    #[test]
    fn codes_are_unique_snake_case_error_statuses() {
        let mut seen = BTreeMap::new();
        for s in CODES {
            assert!(
                seen.insert(s.code, s.status).is_none(),
                "`{}` is listed twice",
                s.code
            );
            assert!(
                s.code
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{}",
                s.code
            );
            assert!(
                (400..600).contains(&s.status),
                "{} has status {}",
                s.code,
                s.status
            );
            assert!(!s.meaning.is_empty(), "{} has no meaning", s.code);
        }
    }

    #[test]
    fn every_429_and_503_carries_retry_after_unless_listed_not_retryable() {
        for s in CODES.iter().filter(|s| s.status == 429 || s.status == 503) {
            let exempt = NOT_RETRYABLE.contains(&s.code);
            assert_eq!(
                s.retry_after_secs == 0,
                exempt,
                "{}: Retry-After and NOT_RETRYABLE disagree",
                s.code
            );
        }
        for code in NOT_RETRYABLE {
            assert!(
                CODES.iter().any(|s| s.code == *code && s.status == 503),
                "{code} is not a listed 503"
            );
        }
    }

    /// The literal codes handed to an `AdminError` constructor anywhere in the production source: (code, status, file).
    fn literal_codes() -> Vec<(String, u16, String)> {
        let by_helper = Regex::new(
            r#"AdminError::(bad_request|conflict|forbidden_because)\(\s*"([a-z0-9_]+)""#,
        )
        .unwrap();
        let by_bad = Regex::new(r#"\bbad\(\s*"([a-z0-9_]+)""#).unwrap();
        let by_new = Regex::new(
            r#"AdminError::new\(\s*(?:axum::http::)?StatusCode::([A-Z_]+),\s*"([a-z0-9_]+)""#,
        )
        .unwrap();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut out = Vec::new();
        for (file, src) in crate::source_scan::production_sources(&root) {
            for c in by_helper.captures_iter(&src) {
                let status = match &c[1] {
                    "bad_request" => 400,
                    "conflict" => 409,
                    _ => 403,
                };
                out.push((c[2].to_string(), status, file.clone()));
            }
            for c in by_bad.captures_iter(&src) {
                out.push((c[1].to_string(), 400, file.clone()));
            }
            for c in by_new.captures_iter(&src) {
                out.push((c[2].to_string(), status_named(&c[1]), file.clone()));
            }
        }
        out
    }

    #[test]
    fn source_codes_are_registered_with_one_status() {
        let found = literal_codes();
        assert!(
            found.len() > 100,
            "the scan found only {} codes",
            found.len()
        );
        let bad: Vec<String> = found
            .iter()
            .filter(|(code, status, _)| !agrees(*status, code))
            .map(|(code, status, file)| {
                format!(
                    "{file}: `{code}` with status {status} (registered: {:?})",
                    status_of(code)
                )
            })
            .collect();
        assert!(
            bad.is_empty(),
            "codes missing from admin/codes.rs or with a second status: {bad:#?}"
        );
    }

    /// The codes built from an input name at run time: `invalid_<id parameter of a route>`, `invalid_<query field of a type other than
    /// String>`, `invalid_<field of a run start>`, `cannot_<user action>_self`. Derived from the sources, so a new route, parameter or
    /// action that builds a code nobody registered fails here, listing it.
    fn built_codes() -> std::collections::BTreeSet<String> {
        let mut want = std::collections::BTreeSet::new();
        for spec in crate::admin::route_table() {
            for seg in spec.path.split('/') {
                if let Some(p) = seg.strip_prefix(':') {
                    // A server id is `:id` or `:<x>_id` (a UUID: the only path parameter type that can fail to parse).
                    if p == "id" || p.ends_with("_id") {
                        want.insert(format!("invalid_{p}"));
                    }
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let sources = crate::source_scan::production_sources(&root);
        let query_types = Regex::new(
            r"(?:StrictQuery<|parse_query::<|parse_query_str::<)([A-Z]\w*)>|let \w+: ([A-Z]\w*) = (?:strict::)?parse_query",
        )
        .unwrap();
        let mut queries = std::collections::BTreeSet::new();
        for (_, src) in &sources {
            for c in query_types.captures_iter(src) {
                queries.insert(c.get(1).or_else(|| c.get(2)).unwrap().as_str().to_string());
            }
        }
        let def = Regex::new(r"(?s)struct (\w+)(?:<[^>]*>)?\s*\{([^}]*)\}").unwrap();
        let field =
            Regex::new(r"(?m)^\s*(?:pub(?:\([a-z]+\))?\s+)?(\w+)\s*:\s*([^,\n]+),").unwrap();
        for (file, src) in &sources {
            if !file.contains("admin") {
                continue;
            }
            for d in def.captures_iter(src) {
                if !queries.contains(&d[1]) || !src.contains(&format!("struct {}", &d[1])) {
                    continue;
                }
                for f in field.captures_iter(&d[2]) {
                    let ty = f[2].trim();
                    let inner = ty
                        .strip_prefix("Option<")
                        .and_then(|t| t.strip_suffix('>'))
                        .unwrap_or(ty);
                    if inner != "String" {
                        want.insert(format!("invalid_{}", &f[1]));
                    }
                }
            }
        }
        let runs = sources
            .iter()
            .find(|(f, _)| f.ends_with("agent_run_api.rs"))
            .expect("agent_run_api.rs")
            .1
            .clone();
        let at = runs.find("fn field_of").expect("field_of");
        let list = &runs[at..at + runs[at..].find(".iter()").unwrap()];
        for c in Regex::new(r#""([a-z_]+)""#).unwrap().captures_iter(list) {
            want.insert(format!("invalid_{}", &c[1]));
        }
        let users = sources
            .iter()
            .find(|(f, _)| f.ends_with("user_routes.rs"))
            .expect("user_routes.rs")
            .1
            .clone();
        for c in Regex::new(r#"StatusAction::\w+ => "(\w+)""#)
            .unwrap()
            .captures_iter(&users)
        {
            want.insert(format!("cannot_{}_self", &c[1]));
        }
        want.insert("cannot_erase_self".into());
        want
    }

    #[test]
    fn built_codes_are_registered() {
        let want = built_codes();
        assert!(want.len() > 15, "the derivation found only {want:?}");
        let missing: Vec<&String> = want.iter().filter(|c| status_of(c).is_none()).collect();
        assert!(
            missing.is_empty(),
            "built from an input name but not registered in admin/codes.rs: {missing:?}"
        );
    }

    #[test]
    fn every_registered_code_is_produced_somewhere() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let all: String = crate::source_scan::production_sources(&root)
            .into_iter()
            .filter(|(f, _)| !f.ends_with("codes.rs"))
            .map(|(_, s)| s)
            .collect();
        // `invalid_since` and `invalid_until` are built as `invalid_{name}` by the audit routes' timestamp parser.
        const BUILT: &[&str] = &["invalid_since", "invalid_until"];
        let built = built_codes();
        let unused: Vec<&str> = CODES
            .iter()
            .map(|s| s.code)
            .filter(|c| {
                !BUILT.contains(c) && !built.contains(*c) && !all.contains(&format!("\"{c}\""))
            })
            .collect();
        assert!(
            unused.is_empty(),
            "registered but never produced: {unused:?}"
        );
    }
}
