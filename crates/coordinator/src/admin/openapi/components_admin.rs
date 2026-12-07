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
        ("Group", group()),
        (
            "GroupMember",
            obj(vec![("user", r("UserRef")), ("source", string())]),
        ),
    ]
}
