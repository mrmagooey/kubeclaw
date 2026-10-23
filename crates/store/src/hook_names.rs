//! The one mapping of reserved hook names (Forgejo #130). Every hook has two spellings, `kubeclaw/on_x` (the original) and
//! `kubeclaw.on_x` (the dotted alias); a manifest's `hooks[]` may declare either. Coordinator, store and the outbox all go
//! through this module so the two spellings cannot drift apart.

/// One of the fourteen-name hook family's seven hooks, independent of spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HookKind {
    OnTurnPre,
    OnTurnPost,
    OnAttachment,
    OnToolResult,
    OnPrincipalDisabled,
    OnPrincipalEnabled,
    OnPrincipalErased,
}

/// Prefix of the original spelling.
pub const SLASH_PREFIX: &str = "kubeclaw/";
/// Prefix of the dotted alias.
pub const DOTTED_PREFIX: &str = "kubeclaw.";

impl HookKind {
    pub const ALL: [HookKind; 7] = [
        HookKind::OnTurnPre,
        HookKind::OnTurnPost,
        HookKind::OnAttachment,
        HookKind::OnToolResult,
        HookKind::OnPrincipalDisabled,
        HookKind::OnPrincipalEnabled,
        HookKind::OnPrincipalErased,
    ];

    /// The original spelling, `kubeclaw/on_x`.
    pub fn slash(self) -> &'static str {
        match self {
            HookKind::OnTurnPre => "kubeclaw/on_turn_pre",
            HookKind::OnTurnPost => "kubeclaw/on_turn_post",
            HookKind::OnAttachment => "kubeclaw/on_attachment",
            HookKind::OnToolResult => "kubeclaw/on_tool_result",
            HookKind::OnPrincipalDisabled => "kubeclaw/on_principal_disabled",
            HookKind::OnPrincipalEnabled => "kubeclaw/on_principal_enabled",
            HookKind::OnPrincipalErased => "kubeclaw/on_principal_erased",
        }
    }

    /// The dotted alias, `kubeclaw.on_x`.
    pub fn dotted(self) -> &'static str {
        match self {
            HookKind::OnTurnPre => "kubeclaw.on_turn_pre",
            HookKind::OnTurnPost => "kubeclaw.on_turn_post",
            HookKind::OnAttachment => "kubeclaw.on_attachment",
            HookKind::OnToolResult => "kubeclaw.on_tool_result",
            HookKind::OnPrincipalDisabled => "kubeclaw.on_principal_disabled",
            HookKind::OnPrincipalEnabled => "kubeclaw.on_principal_enabled",
            HookKind::OnPrincipalErased => "kubeclaw.on_principal_erased",
        }
    }

    /// Both spellings, dotted first (the preferred one).
    pub fn spellings(self) -> [&'static str; 2] {
        [self.dotted(), self.slash()]
    }

    /// The hook an outbox event string (`disabled`, `enabled`, `erased`) delivers to.
    pub fn for_lifecycle_event(event: &str) -> Option<HookKind> {
        match event {
            "disabled" => Some(HookKind::OnPrincipalDisabled),
            "enabled" => Some(HookKind::OnPrincipalEnabled),
            "erased" => Some(HookKind::OnPrincipalErased),
            _ => None,
        }
    }
}

/// The hook a name in either spelling denotes; `None` for anything else.
pub fn canonical(name: &str) -> Option<HookKind> {
    HookKind::ALL
        .into_iter()
        .find(|k| k.slash() == name || k.dotted() == name)
}

/// All fourteen accepted names (dotted and slash, per kind).
pub fn all_names() -> Vec<&'static str> {
    HookKind::ALL
        .into_iter()
        .flat_map(|k| k.spellings())
        .collect()
}

/// True for any name under either reserved prefix, whether or not it is one of the seven hooks. Used by every guard that keeps
/// `kubeclaw/…` and `kubeclaw.…` tool names away from the model and the gateway.
pub fn is_reserved_hook_prefix(name: &str) -> bool {
    name.starts_with(SLASH_PREFIX) || name.starts_with(DOTTED_PREFIX)
}

/// The spelling `hooks` declares for `kind`: dotted when both are present (a seeded manifest may carry both), else whichever
/// is there; `None` when the kind is not declared.
pub fn declared_spelling(hooks: &[String], kind: HookKind) -> Option<&'static str> {
    let has = |s: &str| hooks.iter().any(|h| h == s);
    if has(kind.dotted()) {
        Some(kind.dotted())
    } else if has(kind.slash()) {
        Some(kind.slash())
    } else {
        None
    }
}

/// Kinds that `hooks` declares in BOTH spellings, in `HookKind::ALL` order (a 400 at PUT).
pub fn doubly_declared(hooks: &[String]) -> Vec<HookKind> {
    HookKind::ALL
        .into_iter()
        .filter(|k| hooks.iter().any(|h| h == k.dotted()) && hooks.iter().any(|h| h == k.slash()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_maps_both_spellings_and_nothing_else() {
        for k in HookKind::ALL {
            assert_eq!(canonical(k.slash()), Some(k));
            assert_eq!(canonical(k.dotted()), Some(k));
        }
        for bad in [
            "kubeclaw/on_bogus",
            "kubeclaw.on_bogus",
            "kubeclaw_on_turn_pre",
            "on_turn_pre",
            "KUBECLAW.on_turn_pre",
            "kubeclaw.on_turn_pre ",
            "",
        ] {
            assert_eq!(canonical(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn spellings_are_the_two_prefixes_of_one_suffix() {
        assert_eq!(all_names().len(), 14);
        for k in HookKind::ALL {
            let slash = k.slash().strip_prefix(SLASH_PREFIX).unwrap();
            let dotted = k.dotted().strip_prefix(DOTTED_PREFIX).unwrap();
            assert_eq!(slash, dotted);
        }
        let unique: std::collections::BTreeSet<_> = all_names().into_iter().collect();
        assert_eq!(unique.len(), 14);
    }

    #[test]
    fn reserved_prefix_covers_both_and_not_lookalikes() {
        assert!(is_reserved_hook_prefix("kubeclaw/on_turn_pre"));
        assert!(is_reserved_hook_prefix("kubeclaw.on_turn_pre"));
        assert!(is_reserved_hook_prefix("kubeclaw.anything"));
        assert!(is_reserved_hook_prefix("kubeclaw/link_device"));
        assert!(!is_reserved_hook_prefix("kubeclaw_x"));
        assert!(!is_reserved_hook_prefix("kubeclawx.y"));
        assert!(!is_reserved_hook_prefix("echo"));
    }

    #[test]
    fn declared_spelling_prefers_dotted_and_reports_absence() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let k = HookKind::OnAttachment;
        assert_eq!(
            declared_spelling(&s(&["kubeclaw/on_attachment"]), k),
            Some("kubeclaw/on_attachment")
        );
        assert_eq!(
            declared_spelling(&s(&["kubeclaw.on_attachment"]), k),
            Some("kubeclaw.on_attachment")
        );
        assert_eq!(
            declared_spelling(&s(&["kubeclaw/on_attachment", "kubeclaw.on_attachment"]), k),
            Some("kubeclaw.on_attachment")
        );
        assert_eq!(declared_spelling(&s(&["kubeclaw/on_turn_pre"]), k), None);
        assert_eq!(declared_spelling(&[], k), None);
    }

    #[test]
    fn doubly_declared_finds_only_kinds_with_both_spellings() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            doubly_declared(&s(&[
                "kubeclaw/on_turn_pre",
                "kubeclaw.on_turn_pre",
                "kubeclaw.on_attachment"
            ])),
            vec![HookKind::OnTurnPre]
        );
        assert!(
            doubly_declared(&s(&["kubeclaw/on_turn_pre", "kubeclaw.on_attachment"])).is_empty()
        );
    }

    #[test]
    fn lifecycle_events_map_to_their_hooks() {
        assert_eq!(
            HookKind::for_lifecycle_event("disabled"),
            Some(HookKind::OnPrincipalDisabled)
        );
        assert_eq!(
            HookKind::for_lifecycle_event("enabled"),
            Some(HookKind::OnPrincipalEnabled)
        );
        assert_eq!(
            HookKind::for_lifecycle_event("erased"),
            Some(HookKind::OnPrincipalErased)
        );
        assert_eq!(HookKind::for_lifecycle_event("deleted"), None);
    }

    #[test]
    fn on_tool_result_has_both_spellings_and_is_not_a_lifecycle_event() {
        let k = HookKind::OnToolResult;
        assert_eq!(k.slash(), "kubeclaw/on_tool_result");
        assert_eq!(k.dotted(), "kubeclaw.on_tool_result");
        assert_eq!(canonical("kubeclaw/on_tool_result"), Some(k));
        assert_eq!(canonical("kubeclaw.on_tool_result"), Some(k));
        assert!(HookKind::ALL.contains(&k));
        assert!(all_names().contains(&"kubeclaw.on_tool_result"));
        assert!(all_names().contains(&"kubeclaw/on_tool_result"));
        for e in [
            "disabled",
            "enabled",
            "erased",
            "tool_result",
            "on_tool_result",
        ] {
            assert_ne!(HookKind::for_lifecycle_event(e), Some(k), "{e}");
        }
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            declared_spelling(
                &s(&["kubeclaw/on_tool_result", "kubeclaw.on_tool_result"]),
                k
            ),
            Some("kubeclaw.on_tool_result")
        );
        assert_eq!(
            doubly_declared(&s(&["kubeclaw/on_tool_result", "kubeclaw.on_tool_result"])),
            vec![k]
        );
    }
}
