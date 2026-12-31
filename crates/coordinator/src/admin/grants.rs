//! The canonical list of `admin:<resource>` names (forgejo #23). Every admin
//! route authorises against exactly one of these; role create/update refuses
//! any other `admin:<x>` grant so a typo cannot silently grant nothing.
//! Names are lower-case with underscores. `admin:*` (the superuser grant)
//! stays valid and is not in this list.

/// What each resource covers is documented in `docs/INSTALL.md`
/// ("Admin permissions").
pub const ADMIN_RESOURCES: &[&str] = &[
    "access_grants",
    "agent_profiles",
    "agent_runs",
    "approvals",
    "audit",
    "capabilities",
    "channel_instances",
    "channel_tokens",
    "channels",
    "conversations",
    "exports",
    "groups",
    "quota",
    "registration",
    "roles",
    "sandboxes",
    "schedules",
    "secrets",
    "services",
    "tasks",
    "tool_output_rules",
    "tools",
    "turns",
    "usage",
    "users",
    "volumes",
];

/// `Ok` unless `resource` is `admin:<x>` with `<x>` neither `*` nor canonical;
/// `Err` carries the human message naming the canonical list. Non-admin kinds
/// are not this module's concern.
pub fn check_admin_resource(resource: &str) -> Result<(), String> {
    match resource.strip_prefix("admin:") {
        Some(name) if name != "*" && !ADMIN_RESOURCES.contains(&name) => Err(format!(
            "{resource:?} is not a known admin resource; expected `admin:*` or one of: {}",
            ADMIN_RESOURCES
                .iter()
                .map(|r| format!("admin:{r}"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_alphabetical_and_has_volumes() {
        let mut sorted = ADMIN_RESOURCES.to_vec();
        sorted.sort();
        assert_eq!(sorted, ADMIN_RESOURCES);
        assert!(check_admin_resource("admin:volumes").is_ok());
        assert!(check_admin_resource("admin:tool_output_rules").is_ok());
    }

    #[test]
    fn canonical_names_and_wildcard_pass() {
        for r in ADMIN_RESOURCES {
            assert!(check_admin_resource(&format!("admin:{r}")).is_ok());
        }
        assert!(check_admin_resource("admin:*").is_ok());
        assert!(check_admin_resource("tool:whatever").is_ok());
    }

    #[test]
    fn typos_and_old_spellings_are_refused_with_the_list() {
        for bad in [
            "admin:channel-instances",
            "admin:channel-tokens",
            "admin:role",
            "admin:",
        ] {
            let e = check_admin_resource(bad).unwrap_err();
            assert!(
                e.contains("admin:channel_instances") && e.contains("admin:users"),
                "{e}"
            );
        }
    }

    #[test]
    fn list_is_sorted_underscored_and_unique() {
        let mut v = ADMIN_RESOURCES.to_vec();
        v.sort();
        v.dedup();
        assert_eq!(v, ADMIN_RESOURCES);
        assert!(ADMIN_RESOURCES.iter().all(|r| !r.contains('-')));
    }
}
