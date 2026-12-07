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
        ("Group", group()),
        (
            "GroupMember",
            obj(vec![("user", r("UserRef")), ("source", string())]),
        ),
    ]
}
