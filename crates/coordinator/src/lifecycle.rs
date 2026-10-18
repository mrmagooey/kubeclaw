//! Principal lifecycle hooks (forgejo #99, docs/specs/2026-10-18-v2-principal-lifecycle-hooks.md): the event type here, the
//! delivery worker in the same file (Task 5). Distinct from `secrets::lifecycle`, which reaps services.

/// The three principal-lifecycle events. Not a `turn::hooks::HookKind`: `run_hooks` matches on `HookKind`, so these are never
/// called from a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleEvent {
    Disabled,
    Enabled,
    Erased,
}

impl LifecycleEvent {
    pub const ALL: [LifecycleEvent; 3] = [Self::Disabled, Self::Enabled, Self::Erased];

    /// The outbox `event` column value and the argument `event`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Enabled => "enabled",
            Self::Erased => "erased",
        }
    }

    /// The reserved tool name a capability declares in `hooks[]` and is called with.
    pub fn reserved_name(&self) -> &'static str {
        match self {
            Self::Disabled => "kubeclaw/on_principal_disabled",
            Self::Enabled => "kubeclaw/on_principal_enabled",
            Self::Erased => "kubeclaw/on_principal_erased",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.as_str() == s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_event_names_and_reserved_names_are_exact() {
        assert_eq!(LifecycleEvent::Disabled.as_str(), "disabled");
        assert_eq!(LifecycleEvent::Enabled.as_str(), "enabled");
        assert_eq!(LifecycleEvent::Erased.as_str(), "erased");
        assert_eq!(
            LifecycleEvent::Disabled.reserved_name(),
            "kubeclaw/on_principal_disabled"
        );
        assert_eq!(
            LifecycleEvent::Enabled.reserved_name(),
            "kubeclaw/on_principal_enabled"
        );
        assert_eq!(
            LifecycleEvent::Erased.reserved_name(),
            "kubeclaw/on_principal_erased"
        );
        for e in LifecycleEvent::ALL {
            assert_eq!(LifecycleEvent::parse(e.as_str()), Some(e));
        }
        assert_eq!(LifecycleEvent::parse("deleted"), None);
        assert_eq!(LifecycleEvent::parse(""), None);
    }

    /// The store knows the events as strings (it cannot depend on this crate); this pins the two lists together.
    #[test]
    fn the_enum_agrees_with_the_stores_event_list_and_hook_names() {
        let ours: Vec<&str> = LifecycleEvent::ALL
            .iter()
            .map(LifecycleEvent::as_str)
            .collect();
        assert_eq!(ours, kubeclaw_store::lifecycle_outbox::EVENTS.to_vec());
        for e in LifecycleEvent::ALL {
            assert_eq!(
                kubeclaw_store::lifecycle_outbox::hook_name(e.as_str()).as_deref(),
                Some(e.reserved_name())
            );
        }
    }

    /// Hidden from the model like every `kubeclaw/` name, by the one admission rule the turn loop and the gateway share.
    #[test]
    fn lifecycle_hooks_are_never_offered_to_the_model() {
        let mut tools: Vec<crate::capability::McpTool> = LifecycleEvent::ALL
            .iter()
            .map(|e| crate::capability::McpTool {
                name: e.reserved_name().to_string(),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
            })
            .collect();
        tools.push(crate::capability::McpTool {
            name: "echo".into(),
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
        });
        let admitted = crate::turn::tools::admit_capability_tools("cap", tools);
        let names: Vec<&str> = admitted.iter().map(|(q, _)| q.as_str()).collect();
        assert_eq!(
            names,
            vec!["cap__echo"],
            "control: the ordinary tool stays, the three hooks are dropped"
        );
    }
}
