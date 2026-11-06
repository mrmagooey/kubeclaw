//! The one place a turn-mode delegation token is minted for a callee
//! (spec §4.6): only if the callee's live `uses` is non-empty, and always from
//! the pinned `TurnContext`, never from model arguments.
use super::TurnContext;
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_store::registry::Uses;
use kubeclaw_store::task::TaskId;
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

/// G5c: the delegation of a BACKGROUND tool Job. Task mode (the turn is gone by the time the Job runs), `via =
/// tool:<name>` at depth 1, the task id bound; `epoch: Some(0)` is a placeholder the shape rule requires and job-source
/// admission ignores (a job task has no service principal whose epoch it could track). `ttl` is the effective deadline
/// + 60 s: the Job cannot refresh it, so it lives as long as the task; every request re-checks the row (spec §12).
/// `reporting` (the manifest's `background.reporting`) mints for an empty `uses` too: the Job needs the token for the
/// `tasks/self` routes.
pub(crate) fn job_task_delegation(
    keyring: &KeyRing,
    ctx: &TurnContext,
    task: TaskId,
    tool: &str,
    uses: &Uses,
    reporting: bool,
    ttl: Duration,
) -> anyhow::Result<Option<String>> {
    if uses.is_empty() && !reporting {
        return Ok(None);
    }
    keyring
        .mint_delegation(
            &DelegationClaims {
                sub: ctx.principal.0.to_string(),
                via: format!("tool:{tool}"),
                mode: DelegationMode::Task,
                turn_id: None,
                channel_instance: Some(ctx.channel_instance.clone()),
                conversation_ref: Some(ctx.conversation_ref.clone()),
                depth: 1,
                epoch: Some(0),
                task_id: Some(task.0.to_string()),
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
            kind: crate::turn::TurnKind::Inbound,
            native_identity: None,
            origin: Default::default(),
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
            Uses {
                attachments: true,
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

    #[test]
    fn a_job_delegation_is_task_mode_via_the_tool_with_a_placeholder_epoch_and_the_given_lifetime()
    {
        use kubeclaw_store::task::TaskId;
        let ring = KeyRing::generate("k1");
        let ctx = ctx();
        let task = TaskId(uuid::Uuid::new_v4());
        assert_eq!(
            job_task_delegation(
                &ring,
                &ctx,
                task,
                "scan",
                &Uses::default(),
                false,
                Duration::from_secs(60)
            )
            .unwrap(),
            None,
            "empty uses -> no token"
        );
        let uses = Uses {
            llm: true,
            ..Default::default()
        };
        for deadline in [1u64, 86_400, 604_800] {
            let ttl = Duration::from_secs(deadline) + crate::config::BACKGROUND_TOKEN_SLACK;
            let tok = job_task_delegation(&ring, &ctx, task, "scan", &uses, false, ttl)
                .unwrap()
                .expect("non-empty uses -> token");
            let c = ring
                .verify_delegation(&tok)
                .expect("a multi-day delegation verifies as minted");
            assert_eq!(
                (c.mode, c.via.as_str(), c.depth, c.epoch),
                (
                    kubeclaw_broker::DelegationMode::Task,
                    "tool:scan",
                    1,
                    Some(0)
                )
            );
            assert_eq!(c.task_id, Some(task.0.to_string()));
            assert_eq!(
                c.turn_id, None,
                "no turn id: the turn is gone by the time the Job runs"
            );
            assert_eq!(
                (c.channel_instance.as_deref(), c.conversation_ref.as_deref()),
                (Some("chan-1"), Some("conv-1"))
            );
            assert_eq!(c.sub, ctx.principal.0.to_string());
        }
        // Mint-time shape rule: an empty conversation_ref is refused (the start sequence turns it into a model-visible error).
        let mut bad = self::ctx();
        bad.conversation_ref = String::new();
        assert!(
            job_task_delegation(&ring, &bad, task, "scan", &uses, false, Duration::from_secs(60)).is_err()
        );
    }

    #[test]
    fn reporting_mints_the_task_delegation_for_an_empty_uses_and_a_plain_empty_uses_still_gets_none() {
        use kubeclaw_store::task::TaskId;
        let ring = KeyRing::generate("k1");
        let ctx = ctx();
        let task = TaskId(uuid::Uuid::new_v4());
        let ttl = Duration::from_secs(3600) + crate::config::BACKGROUND_TOKEN_SLACK;
        assert_eq!(job_task_delegation(&ring, &ctx, task, "scan", &Uses::default(), false, ttl).unwrap(), None);
        let tok = job_task_delegation(&ring, &ctx, task, "scan", &Uses::default(), true, ttl)
            .unwrap()
            .expect("reporting alone mints");
        let c = ring.verify_delegation(&tok).unwrap();
        assert_eq!((c.mode, c.via.as_str(), c.depth, c.epoch), (kubeclaw_broker::DelegationMode::Task, "tool:scan", 1, Some(0)));
        assert_eq!(c.task_id, Some(task.0.to_string()));
        assert_eq!((c.channel_instance.as_deref(), c.conversation_ref.as_deref()), (Some("chan-1"), Some("conv-1")));
    }
}
