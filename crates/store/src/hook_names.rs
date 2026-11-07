//! The one mapping of reserved hook names (Forgejo #130). Every hook has two spellings, `kubeclaw/on_x` (the original) and
//! `kubeclaw.on_x` (the dotted alias); a manifest's `hooks[]` may declare either. Coordinator, store and the outbox all go
//! through this module so the two spellings cannot drift apart.

/// One of the twenty-name hook family's ten hooks, independent of spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HookKind {
    OnTurnPre,
    OnTurnPost,
    OnAttachment,
    OnToolResult,
    OnToolCall,
    OnTurnReply,
    OnPrincipalDisabled,
    OnPrincipalEnabled,
    OnPrincipalErased,
    OnTaskComplete,
}

/// Prefix of the original spelling.
pub const SLASH_PREFIX: &str = "kubeclaw/";
/// Prefix of the dotted alias.
pub const DOTTED_PREFIX: &str = "kubeclaw.";

impl HookKind {
    pub const ALL: [HookKind; 10] = [
        HookKind::OnTurnPre,
        HookKind::OnTurnPost,
        HookKind::OnAttachment,
        HookKind::OnToolResult,
        HookKind::OnToolCall,
        HookKind::OnTurnReply,
        HookKind::OnPrincipalDisabled,
        HookKind::OnPrincipalEnabled,
        HookKind::OnPrincipalErased,
        HookKind::OnTaskComplete,
    ];

    /// The original spelling, `kubeclaw/on_x`.
    pub fn slash(self) -> &'static str {
        match self {
            HookKind::OnTurnPre => "kubeclaw/on_turn_pre",
            HookKind::OnTurnPost => "kubeclaw/on_turn_post",
            HookKind::OnAttachment => "kubeclaw/on_attachment",
            HookKind::OnToolResult => "kubeclaw/on_tool_result",
            HookKind::OnToolCall => "kubeclaw/on_tool_call",
            HookKind::OnTurnReply => "kubeclaw/on_turn_reply",
            HookKind::OnPrincipalDisabled => "kubeclaw/on_principal_disabled",
            HookKind::OnPrincipalEnabled => "kubeclaw/on_principal_enabled",
            HookKind::OnPrincipalErased => "kubeclaw/on_principal_erased",
            HookKind::OnTaskComplete => "kubeclaw/on_task_complete",
        }
    }

    /// The dotted alias, `kubeclaw.on_x`.
    pub fn dotted(self) -> &'static str {
        match self {
            HookKind::OnTurnPre => "kubeclaw.on_turn_pre",
            HookKind::OnTurnPost => "kubeclaw.on_turn_post",
            HookKind::OnAttachment => "kubeclaw.on_attachment",
            HookKind::OnToolResult => "kubeclaw.on_tool_result",
            HookKind::OnToolCall => "kubeclaw.on_tool_call",
            HookKind::OnTurnReply => "kubeclaw.on_turn_reply",
            HookKind::OnPrincipalDisabled => "kubeclaw.on_principal_disabled",
            HookKind::OnPrincipalEnabled => "kubeclaw.on_principal_enabled",
            HookKind::OnPrincipalErased => "kubeclaw.on_principal_erased",
            HookKind::OnTaskComplete => "kubeclaw.on_task_complete",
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

    /// The four guard kinds: a malfunction is judged per row (`on_error`), a verdict can veto, and `hook_config.scope` may be
    /// `"all"` (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md D2). The one definition the validator, the admin permission
    /// check and the coordinator share.
    pub fn is_guard(self) -> bool {
        matches!(
            self,
            HookKind::OnTurnPre | HookKind::OnToolResult | HookKind::OnTurnReply | HookKind::OnToolCall
        )
    }
}

/// The hook a name in either spelling denotes; `None` for anything else.
pub fn canonical(name: &str) -> Option<HookKind> {
    HookKind::ALL
        .into_iter()
        .find(|k| k.slash() == name || k.dotted() == name)
}

/// All twenty accepted names (dotted and slash, per kind).
pub fn all_names() -> Vec<&'static str> {
    HookKind::ALL
        .into_iter()
        .flat_map(|k| k.spellings())
        .collect()
}

/// True for any name under either reserved prefix, whether or not it is one of the ten hooks. Used by every guard that keeps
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
    fn is_guard_is_exactly_the_four_guard_kinds() {
        let want = [
            (HookKind::OnTurnPre, true),
            (HookKind::OnTurnPost, false),
            (HookKind::OnAttachment, false),
            (HookKind::OnToolResult, true),
            (HookKind::OnToolCall, true),
            (HookKind::OnTurnReply, true),
            (HookKind::OnPrincipalDisabled, false),
            (HookKind::OnPrincipalEnabled, false),
            (HookKind::OnPrincipalErased, false),
            (HookKind::OnTaskComplete, false),
        ];
        assert_eq!(want.len(), HookKind::ALL.len(), "the table covers every kind");
        for (k, guard) in want {
            assert_eq!(k.is_guard(), guard, "{k:?}");
        }
    }

    #[test]
    fn on_tool_call_has_both_spellings_and_resolves_like_every_other_kind() {
        let k = HookKind::OnToolCall;
        assert_eq!(k.slash(), "kubeclaw/on_tool_call");
        assert_eq!(k.dotted(), "kubeclaw.on_tool_call");
        assert_eq!(k.spellings(), ["kubeclaw.on_tool_call", "kubeclaw/on_tool_call"]);
        assert_eq!(canonical("kubeclaw/on_tool_call"), Some(k));
        assert_eq!(canonical("kubeclaw.on_tool_call"), Some(k));
        assert_eq!(canonical("kubeclaw.on_tool_calls"), None);
        assert_eq!(canonical("on_tool_call"), None);
        assert!(HookKind::ALL.contains(&k));
        assert!(all_names().contains(&"kubeclaw.on_tool_call") && all_names().contains(&"kubeclaw/on_tool_call"));
        assert!(is_reserved_hook_prefix("kubeclaw.on_tool_call"));
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(declared_spelling(&s(&["kubeclaw/on_tool_call"]), k), Some("kubeclaw/on_tool_call"));
        assert_eq!(
            declared_spelling(&s(&["kubeclaw/on_tool_call", "kubeclaw.on_tool_call"]), k),
            Some("kubeclaw.on_tool_call"),
            "dotted preferred"
        );
        assert_eq!(declared_spelling(&s(&["kubeclaw/on_tool_result"]), k), None, "a lookalike is not it");
        assert_eq!(doubly_declared(&s(&["kubeclaw/on_tool_call", "kubeclaw.on_tool_call"])), vec![k]);
        for e in ["disabled", "enabled", "erased", "tool_call", "call"] {
            assert_ne!(HookKind::for_lifecycle_event(e), Some(k), "{e}");
        }
    }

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
        assert_eq!(all_names().len(), 20);
        for k in HookKind::ALL {
            let slash = k.slash().strip_prefix(SLASH_PREFIX).unwrap();
            let dotted = k.dotted().strip_prefix(DOTTED_PREFIX).unwrap();
            assert_eq!(slash, dotted);
        }
        let unique: std::collections::BTreeSet<_> = all_names().into_iter().collect();
        assert_eq!(unique.len(), 20);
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

    #[test]
    fn on_task_complete_has_both_spellings_and_resolves_like_every_other_kind() {
        let k = HookKind::OnTaskComplete;
        assert_eq!(k.slash(), "kubeclaw/on_task_complete");
        assert_eq!(k.dotted(), "kubeclaw.on_task_complete");
        assert_eq!(k.spellings(), ["kubeclaw.on_task_complete", "kubeclaw/on_task_complete"]);
        assert_eq!(canonical("kubeclaw/on_task_complete"), Some(k));
        assert_eq!(canonical("kubeclaw.on_task_complete"), Some(k));
        assert_eq!(canonical("kubeclaw.on_task_completed"), None);
        assert_eq!(canonical("on_task_complete"), None);
        assert!(is_reserved_hook_prefix("kubeclaw.on_task_complete"));
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(declared_spelling(&s(&["kubeclaw/on_task_complete"]), k), Some("kubeclaw/on_task_complete"));
        assert_eq!(
            declared_spelling(&s(&["kubeclaw/on_task_complete", "kubeclaw.on_task_complete"]), k),
            Some("kubeclaw.on_task_complete"),
            "dotted preferred"
        );
        assert_eq!(declared_spelling(&s(&["kubeclaw/on_turn_post"]), k), None);
        assert_eq!(doubly_declared(&s(&["kubeclaw/on_task_complete", "kubeclaw.on_task_complete"])), vec![k]);
        // not a lifecycle event
        for e in ["disabled", "enabled", "erased", "task_completed", "completed"] {
            assert_ne!(HookKind::for_lifecycle_event(e), Some(k), "{e}");
        }
    }

    #[test]
    fn on_turn_reply_round_trips_in_both_spellings_and_is_not_a_lifecycle_kind() {
        assert_eq!(
            canonical("kubeclaw.on_turn_reply"),
            Some(HookKind::OnTurnReply)
        );
        assert_eq!(
            canonical("kubeclaw/on_turn_reply"),
            Some(HookKind::OnTurnReply)
        );
        assert_eq!(HookKind::OnTurnReply.dotted(), "kubeclaw.on_turn_reply");
        assert_eq!(HookKind::OnTurnReply.slash(), "kubeclaw/on_turn_reply");
        assert_eq!(HookKind::ALL.len(), 10);
        assert_eq!(all_names().len(), 20);
        for event in ["disabled", "enabled", "erased", "reply"] {
            assert_ne!(
                HookKind::for_lifecycle_event(event),
                Some(HookKind::OnTurnReply),
                "{event}"
            );
        }
        let both = vec![
            "kubeclaw/on_turn_reply".to_string(),
            "kubeclaw.on_turn_reply".to_string(),
        ];
        assert_eq!(
            declared_spelling(&both, HookKind::OnTurnReply),
            Some("kubeclaw.on_turn_reply")
        );
        assert_eq!(doubly_declared(&both), vec![HookKind::OnTurnReply]);
        assert_eq!(
            declared_spelling(
                &["kubeclaw/on_turn_reply".to_string()],
                HookKind::OnTurnReply
            ),
            Some("kubeclaw/on_turn_reply")
        );
    }
}
