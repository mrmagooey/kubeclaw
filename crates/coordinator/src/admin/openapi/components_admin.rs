//! The component schemas of the operator (`/admin/*`) API: objects shared by several routes, written once.

use serde_json::Value;

use super::schema::*;

pub const USER_STATUSES: &[&str] = &["active", "disabled", "pending"];

/// A user as the operator routes show it.
fn user() -> Value {
    obj(vec![
        ("id", uuid()),
        ("username", string()),
        ("status", enum_of(USER_STATUSES)),
        ("created_at", ts_or_null()),
        ("status_changed_at", ts_or_null()),
        ("integration", boolean()),
    ])
}

fn erase_report() -> Value {
    obj(vec![
        ("conversations_erased", integer()),
        ("native_identity_scrubbed", integer()),
        ("schedules_removed", integer()),
        ("tasks_scrubbed", integer()),
        ("services_removed", integer()),
        ("secrets_removed", integer()),
        ("role_bindings_removed", integer()),
        ("conversation_members_removed", integer()),
        ("rationale_scrubbed", integer()),
        ("access_grants_removed", integer()),
        ("delegate_decisions_cleared", integer()),
        ("volumes_pending", integer()),
    ])
}

fn registration() -> Value {
    obj(vec![
        ("mode", enum_of(&["open", "closed", "approval"])),
        ("allowed_groups", array(string())),
        ("allowed_email_domains", array(string())),
        ("pending_max", integer()),
        ("updated_at", ts()),
        ("updated_by", nullable(string())),
    ])
}

fn identity() -> Value {
    obj(vec![
        ("user", r("UserRef")),
        ("provider", string()),
        ("subject", string()),
        ("fingerprint_pinned", boolean()),
        ("needs_relink", boolean()),
    ])
}

fn role() -> Value {
    obj(vec![
        ("name", string()),
        ("permissions", array(r("Permission"))),
    ])
}

const SUBJECT_KINDS: &[&str] = &["user", "group", "channel_instance"];

fn binding() -> Value {
    obj(vec![
        ("role", string()),
        ("subject_kind", enum_of(SUBJECT_KINDS)),
        ("subject", string()),
        ("user", nullable(r("UserRef"))),
    ])
}

fn group() -> Value {
    obj(vec![
        ("name", string()),
        ("local_members", integer()),
        ("idp_members", integer()),
    ])
}

fn via() -> Value {
    obj(vec![
        ("role", string()),
        ("subject_kind", enum_of(&["user", "group"])),
        ("group", nullable(string())),
    ])
}

fn effective_permission() -> Value {
    obj(vec![
        ("verb", enum_of(&["invoke", "read", "admin"])),
        ("resource", string()),
        ("via", array(r("PermissionVia"))),
    ])
}

/// A grant of the user as shown inside the effective-permissions report: the counterpart under `key`.
fn delegated_grant(counterpart: &str) -> Value {
    obj(vec![
        ("id", uuid()),
        (counterpart, r("UserRef")),
        ("scopes", array(r("Scope"))),
        ("expires_at", ts_or_null()),
        ("active", boolean()),
    ])
}

fn effective_permissions() -> Value {
    let delegated = obj(vec![
        ("as_delegate", array(delegated_grant("target"))),
        ("as_target", array(delegated_grant("delegate"))),
        ("truncated", boolean()),
    ]);
    obj(vec![
        ("user", r("UserRef")),
        ("status", enum_of(USER_STATUSES)),
        ("permissions", array(r("EffectivePermission"))),
        ("is_operator", boolean()),
        // `null` for a caller without `read admin:access_grants`.
        ("delegated", nullable(delegated)),
        (
            "api_keys",
            obj(vec![
                ("count", integer()),
                ("approvals_count", integer()),
                ("tool_scoped_count", integer()),
            ]),
        ),
        (
            "ceiling",
            nullable(obj(vec![
                ("channel_instance", string()),
                ("roles", array(string())),
                ("cap_role", nullable(string())),
                ("permissions", array(r("Permission"))),
            ])),
        ),
        ("effective_on_channel", nullable(array(r("Permission")))),
    ])
}

fn authz_check() -> Value {
    obj(vec![
        ("user", r("UserRef")),
        ("allowed", boolean()),
        (
            "reason",
            enum_of(&[
                "allowed",
                "user_inactive",
                "no_grant",
                "ceiling_denied",
                "cap_denied",
            ]),
        ),
        (
            "matched",
            nullable(obj(vec![
                ("verb", enum_of(&["invoke", "read", "admin"])),
                ("resource", string()),
                ("via", array(r("PermissionVia"))),
            ])),
        ),
        (
            "ceiling",
            nullable(obj(vec![
                ("roles", array(string())),
                ("cap_role", nullable(string())),
                ("allowed", boolean()),
            ])),
        ),
        ("user_status", enum_of(USER_STATUSES)),
    ])
}

fn watchers() -> Value {
    let operator = obj(vec![
        ("user", r("UserRef")),
        ("via", array(r("PermissionVia"))),
        (
            "sees",
            array(enum_of(&[
                "approvals",
                "turns",
                "agent_runs",
                "tasks",
                "usage",
                "audit",
                "conversations",
            ])),
        ),
    ]);
    obj(vec![
        ("user", r("UserRef")),
        // `null` for a caller without `read admin:access_grants`.
        ("delegates", nullable(array(r("AccessGrant")))),
        ("operators", array(operator)),
        ("truncated", boolean()),
    ])
}

/// The operator's approval view: the owner's object (without `arguments`) plus the owner as `user`.
fn admin_approval() -> Value {
    let mut props = super::components::approval_props();
    props.push(("user", r("UserRef")));
    obj(props)
}

fn agent_profile() -> Value {
    obj(vec![
        ("name", string()),
        ("description", string()),
        ("system_prompt", string()),
        ("model", nullable(string())),
        ("tools", array(string())),
        ("max_iterations", integer()),
        ("max_output_tokens", nullable(integer())),
        ("timeout_secs", integer()),
        ("default_deadline_secs", integer()),
        ("modes", enum_of(&["foreground", "background", "both"])),
        ("thinking_budget_tokens", nullable(integer())),
        ("updated_at", ts()),
    ])
}

/// The keys every run of the operator views carries (`run_view::base` and the agent counters).
fn op_run_base(kind: &str) -> Vec<(&'static str, Value)> {
    vec![
        ("id", uuid()),
        ("kind", constant(kind)),
        ("user", r("UserRef")),
        ("status", r("RunStatus")),
        ("terminal", boolean()),
        ("created_at", ts()),
        ("started_at", ts_or_null()),
        ("ended_at", ts_or_null()),
        ("deadline_at", ts_or_null()),
        ("approvals", boolean()),
        ("api_key", nullable(r("ApiKeyLabel"))),
        ("profile", string()),
        ("iterations", integer()),
        ("tool_calls", integer()),
        ("model_calls", integer()),
        ("input_tokens", integer()),
        ("output_tokens", integer()),
        ("approval_count", integer()),
        ("is_error", nullable(boolean())),
        ("mode", enum_of(&["foreground", "background"])),
        ("conversation_id", uuid()),
        ("channel_instance", string()),
        ("conversation_ref", string()),
        ("parent_turn_id", string()),
        ("parent_tool_use_id", string()),
        ("task_id", nullable(uuid())),
        ("model", nullable(string())),
        ("started_by", enum_of(&["model", "capability", "api"])),
        ("started_via", nullable(string())),
    ]
}

/// The operator's view of an agent run (list item).
fn op_agent_run_item() -> Value {
    let mut p = op_run_base("agent_run");
    p.push(("result_preview", string()));
    obj(p)
}

/// The operator's view of a direct tool call: it names the tool and withholds the task, the result, the preview and the attachments.
fn op_tool_call_item() -> Value {
    let mut p = op_run_base("tool_call");
    p.push(("tool", nullable(string())));
    obj(p)
}

fn op_run_detail(mut p: Vec<(&'static str, Value)>) -> Value {
    p.extend([
        ("profile_snapshot", any()),
        ("effective_tools", any()),
        ("owner_instance", nullable(uuid())),
        ("lease_until", ts_or_null()),
        ("resume_count", integer()),
        ("compactions", integer()),
        ("run_depth", integer()),
        ("parent_run_id", nullable(uuid())),
        ("pending_approval_id", nullable(uuid())),
    ]);
    obj(p)
}

fn op_agent_run() -> Value {
    let mut p = op_run_base("agent_run");
    p.extend([
        ("result_preview", string()),
        ("task", string()),
        ("attachments", any()),
    ]);
    op_run_detail(p)
}

fn op_tool_call() -> Value {
    let mut p = op_run_base("tool_call");
    p.push(("tool", nullable(string())));
    op_run_detail(p)
}

fn task_props() -> Vec<(&'static str, Value)> {
    vec![
        ("id", uuid()),
        ("source", string()),
        ("capability", string()),
        ("external_id", string()),
        ("user", r("UserRef")),
        ("channel_instance", string()),
        ("conversation_ref", string()),
        ("origin_turn_id", string()),
        ("description", string()),
        (
            "status",
            enum_of(&["running", "completed", "failed", "cancelled", "timed_out"]),
        ),
        (
            "delivery",
            enum_of(&["none", "pending", "delivered", "undeliverable"]),
        ),
        ("delivery_attempts", integer()),
        ("delivery_reason", nullable(string())),
        ("created_at", ts()),
        ("deadline_at", ts()),
        ("ended_at", ts_or_null()),
        ("delivered_at", ts_or_null()),
        ("group", nullable(string())),
        ("cancelled_by", nullable(r("UserRef"))),
        ("result_is_error", nullable(boolean())),
        ("result_preview", nullable(string())),
        (
            "result_filtered",
            enum_of(&["none", "redacted", "withheld"]),
        ),
        ("result_pruned_at", ts_or_null()),
        ("nested_calls", integer()),
    ]
}

fn schedule() -> Value {
    let trigger = one_of(vec![obj(vec![("cron", string())]), obj(vec![("at", ts())])]);
    obj(vec![
        ("id", uuid()),
        ("user", r("UserRef")),
        ("channel_instance", string()),
        ("conversation_ref", string()),
        ("trigger", trigger),
        ("next_fire_at", ts_or_null()),
        ("payload", string()),
        ("status", enum_of(&["active", "cancelled", "failed"])),
        ("failed_reason", nullable(string())),
        ("pending_delivery", boolean()),
        ("created_at", ts()),
        ("cancelled_at", ts_or_null()),
        ("cancelled_by", nullable(r("UserRef"))),
    ])
}

/// The operator components, by name.
pub fn schemas() -> Vec<(&'static str, Value)> {
    vec![
        ("User", user()),
        ("UserEraseReport", erase_report()),
        ("Registration", registration()),
        ("Identity", identity()),
        ("Role", role()),
        ("Binding", binding()),
        (
            "BindingCreated",
            extend(
                &binding(),
                vec![
                    ("warnings", array(string())),
                    ("ceiling", nullable(string())),
                ],
            ),
        ),
        ("PermissionVia", via()),
        ("EffectivePermission", effective_permission()),
        ("EffectivePermissions", effective_permissions()),
        ("AuthzCheck", authz_check()),
        ("Watchers", watchers()),
        ("AdminApproval", admin_approval()),
        ("AgentProfile", agent_profile()),
        (
            "AgentProfilePut",
            extend(&agent_profile(), vec![("warnings", array(string()))]),
        ),
        ("OperatorAgentRunItem", op_agent_run_item()),
        ("OperatorToolCallItem", op_tool_call_item()),
        ("OperatorAgentRun", op_agent_run()),
        ("OperatorToolCall", op_tool_call()),
        ("Task", obj(task_props())),
        (
            "TaskToolCall",
            without(&obj(task_props()), &["description", "result_preview"]),
        ),
        (
            "TaskDetail",
            extend(&obj(task_props()), vec![("result_content", any())]),
        ),
        (
            "Turn",
            obj(vec![
                ("id", string()),
                ("channel_instance", string()),
                ("conversation_ref", string()),
                ("user", r("UserRef")),
                ("status", enum_of(&["running", "queued"])),
                ("created_at", ts()),
                ("started_at", ts_or_null()),
                ("cancelling", boolean()),
            ]),
        ),
        ("Schedule", schedule()),
        ("Group", group()),
        (
            "GroupMember",
            obj(vec![("user", r("UserRef")), ("source", string())]),
        ),
    ]
}
