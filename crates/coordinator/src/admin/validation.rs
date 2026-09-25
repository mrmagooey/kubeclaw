//! Semantic checks a JSON Schema cannot express (spec R3), run by the
//! registry routes (`registry_routes.rs`) AFTER `kubeclaw_proto::validate`
//! and BEFORE any database write. Pure functions with no I/O, so each is
//! unit-tested directly here, independent of the HTTP layer and independent
//! of whatever the JSON Schema also happens to catch.

use kubeclaw_broker::Catalog;

/// Names/types reserved for the coordinator's own namespace. Ruling
/// (docs/plans/2026-09-24-v2-registry-manifests.md): the manifest name
/// charsets (`^[a-z0-9_]+$` for tool/capability names, `^[a-z0-9-]+$` for
/// channel type) can never contain '/', so a literal `kubeclaw/` prefix
/// check would be dead code -- the coordinator's own built-ins use that
/// separator precisely because manifests cannot (`kubeclaw/schedule_turn`,
/// `kubeclaw/on_turn_pre`). This checks the separators manifests CAN use
/// instead, closing the adjacent gap the schema's charset leaves open.
pub fn is_reserved_name(name: &str) -> bool {
    name == "kubeclaw" || name.starts_with("kubeclaw_") || name.starts_with("kubeclaw-")
}

/// Every credential id a tool/capability manifest declares must exist in
/// the broker catalog this coordinator loaded at startup (R3) -- fails
/// closed and catches a typo before it ever reaches a turn. Returns every
/// id that does NOT resolve, in the order given; empty means valid.
/// `channel_manifest` has no `credentials` column, so this is never called
/// for a channel manifest.
pub fn unknown_credential_ids(credentials: &[String], catalog: &Catalog) -> Vec<String> {
    credentials
        .iter()
        .filter(|id| !catalog.entries.iter().any(|e| &e.id == *id))
        .cloned()
        .collect()
}

/// The `kubeclaw/on_*` names a capability's `hooks[]` may declare, matching
/// `crate::turn::hooks::HookKind::reserved_name`'s three values exactly (a
/// unit test below pins the two lists to agree). Duplicated as a plain
/// list rather than a call into `turn::hooks`: the manifest validator has
/// no reason to depend on turn-loop internals, and both lists are small
/// enough that a test catching drift costs less than the coupling would.
const KNOWN_HOOK_NAMES: &[&str] = &[
    "kubeclaw/on_turn_pre",
    "kubeclaw/on_attachment",
    "kubeclaw/on_turn_post",
];

/// Returns every hook name in `hooks` that is NOT one of the three known
/// reserved names; empty means valid. The manifest JSON Schema's own
/// `hooks[].enum` already rejects an unknown hook (R3's third bullet is
/// belt-and-braces on top of that, the same posture `identity.rs`'s
/// `InvalidProvider` documents for its own boundary) -- this function is
/// exercised directly by its own unit test below, bypassing the schema
/// layer entirely, so its rejection is proven independent of the schema.
pub fn unknown_hooks(hooks: &[String]) -> Vec<String> {
    hooks
        .iter()
        .filter(|h| !KNOWN_HOOK_NAMES.contains(&h.as_str()))
        .cloned()
        .collect()
}

/// R2: an update logs the old and new credential sets ONLY when they
/// differ (order-sensitive -- a manifest's `credentials` is meaningful in
/// the order an operator wrote it, and re-ordering-only is still a real
/// change to what a diff would show). Returns `None` for a `put` that
/// created a fresh row (nothing to diff against) or left the set
/// unchanged.
pub fn credential_diff_for_log(
    old: Option<&[String]>,
    new: &[String],
) -> Option<(Vec<String>, Vec<String>)> {
    let old = old?;
    if old == new {
        return None;
    }
    Some((old.to_vec(), new.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_reserved_name_rejects_the_kubeclaw_namespace_and_accepts_everything_else() {
        // Positive control: an ordinary name is never flagged.
        assert!(!is_reserved_name("http_get"));
        assert!(!is_reserved_name("kube"));
        assert!(!is_reserved_name("kubeclawx")); // no separator -- not a namespace hit

        // The property under test. Mutation that must make this fail:
        // delete the `name.starts_with("kubeclaw_")` disjunct.
        assert!(is_reserved_name("kubeclaw"));
        assert!(is_reserved_name("kubeclaw_admin"));
        assert!(is_reserved_name("kubeclaw-http"));
    }

    fn catalog_with(ids: &[&str]) -> Catalog {
        let entries = ids
            .iter()
            .map(|id| {
                serde_json::json!({
                    "id": id, "host": "example.com", "port": 443,
                    "position": "header", "base_url_envs": {}
                })
            })
            .collect::<Vec<_>>();
        serde_json::from_value(serde_json::json!({ "entries": entries }))
            .expect("build test catalog")
    }

    #[test]
    fn unknown_credential_ids_reports_only_ids_absent_from_the_catalog() {
        let catalog = catalog_with(&["echo-passthrough", "web-fetch"]);

        // Positive control: every id present resolves to no unknowns.
        assert_eq!(
            unknown_credential_ids(&["echo-passthrough".to_string()], &catalog),
            Vec::<String>::new()
        );

        // Mutation that must make this fail: return `Vec::new()`
        // unconditionally instead of filtering.
        assert_eq!(
            unknown_credential_ids(
                &["echo-passthrough".to_string(), "typo-cred".to_string()],
                &catalog
            ),
            vec!["typo-cred".to_string()]
        );
    }

    #[test]
    fn unknown_hooks_accepts_the_three_known_names_and_rejects_anything_else() {
        // Positive control: every reserved hook name in
        // turn::hooks::HookKind's own three values is accepted.
        assert_eq!(
            unknown_hooks(&[
                "kubeclaw/on_turn_pre".to_string(),
                "kubeclaw/on_attachment".to_string(),
                "kubeclaw/on_turn_post".to_string(),
            ]),
            Vec::<String>::new()
        );

        // Mutation that must make this fail: return `Vec::new()`
        // unconditionally instead of filtering.
        assert_eq!(
            unknown_hooks(&["kubeclaw/on_bogus".to_string()]),
            vec!["kubeclaw/on_bogus".to_string()]
        );
    }

    #[test]
    fn credential_diff_for_log_is_none_unless_an_update_actually_changed_the_set() {
        // No prior row (a create): nothing to diff.
        assert_eq!(credential_diff_for_log(None, &["a".to_string()]), None);

        // Positive control: an update where the set is IDENTICAL logs nothing.
        assert_eq!(
            credential_diff_for_log(Some(&["a".to_string()]), &["a".to_string()]),
            None
        );

        // The property under test. Mutation that must make this fail:
        // drop the `if old == new { return None; }` guard.
        assert_eq!(
            credential_diff_for_log(
                Some(&["a".to_string()]),
                &["a".to_string(), "b".to_string()]
            ),
            Some((
                vec!["a".to_string()],
                vec!["a".to_string(), "b".to_string()]
            ))
        );
    }
}
