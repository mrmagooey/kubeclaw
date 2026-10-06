//! The one place a turn-mode delegation token is minted for a callee
//! (spec §4.6): only if the callee's live `uses` is non-empty, and always from
//! the pinned `TurnContext`, never from model arguments.
use super::TurnContext;
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_store::registry::Uses;
use std::time::Duration;

pub(crate) fn turn_delegation(
    keyring: &KeyRing,
    ctx: &TurnContext,
    via: String,
    uses: &Uses,
    ttl: Duration,
) -> anyhow::Result<Option<String>> {
    if uses.is_empty() {
        return Ok(None);
    }
    keyring
        .mint_delegation(
            &DelegationClaims {
                sub: ctx.principal.0.to_string(),
                via,
                mode: DelegationMode::Turn,
                turn_id: Some(ctx.turn_id.0.clone()),
                channel_instance: Some(ctx.channel_instance.clone()),
                conversation_ref: Some(ctx.conversation_ref.clone()),
                depth: 1,
                epoch: None,
                task_id: None,
            },
            ttl,
        )
        .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_broker::DelegationMode;
    use kubeclaw_store::registry::Uses;

    fn ctx() -> TurnContext {
        TurnContext {
            conversation: crate::ids::ConversationId(uuid::Uuid::new_v4()),
            principal: kubeclaw_store::PrincipalId(uuid::Uuid::new_v4()),
            channel_instance: "chan-1".into(),
            conversation_ref: "conv-1".into(),
            turn_id: crate::ids::TurnId("turn-1".into()),
        }
    }

    #[test]
    fn minted_only_when_uses_is_non_empty_and_pins_the_turn_context() {
        let ring = KeyRing::generate("k1");
        let ctx = ctx();
        let none = turn_delegation(
            &ring,
            &ctx,
            "capability:x".into(),
            &Uses::default(),
            Duration::from_secs(35),
        )
        .unwrap();
        assert_eq!(none, None, "empty uses -> no token");
        for uses in [
            Uses {
                llm: true,
                capabilities: vec![],
                ..Default::default()
            },
            Uses {
                llm: false,
                capabilities: vec!["y".into()],
                ..Default::default()
            },
            Uses {
                embeddings: true,
                ..Default::default()
            },
            Uses {
                chat: true,
                ..Default::default()
            },
        ] {
            let tok = turn_delegation(
                &ring,
                &ctx,
                "capability:x".into(),
                &uses,
                Duration::from_secs(35),
            )
            .unwrap()
            .expect("non-empty uses -> token");
            let c = ring.verify_delegation(&tok).unwrap();
            assert_eq!(c.sub, ctx.principal.0.to_string());
            assert_eq!(c.via, "capability:x");
            assert_eq!(c.mode, DelegationMode::Turn);
            assert_eq!(c.turn_id.as_deref(), Some("turn-1"));
            assert_eq!(c.channel_instance.as_deref(), Some("chan-1"));
            assert_eq!(c.conversation_ref.as_deref(), Some("conv-1"));
            assert_eq!((c.depth, c.epoch), (1, None));
        }
    }
}
