//! The one place a turn-mode delegation token is minted for a callee
//! (spec §4.6): only if the callee's live `uses` is non-empty, and always from
//! the pinned `TurnContext`, never from model arguments.
use super::TurnContext;
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing, ScopeClaim};
use kubeclaw_store::registry::Uses;
use kubeclaw_store::task::TaskId;
use std::time::Duration;

/// `epoch` is the turn's execution epoch (`LiveTurns::epoch`, 0 for a first execution and for a turn that is not live): the token carries it
/// (absent when 0) and the gateway refuses a token whose epoch is not the live turn's, so a token of an attempt cut by a restart dies
/// with it. `cid` is the id of the call the token is minted for.
#[allow(clippy::too_many_arguments)]
fn turn_delegation(
    keyring: &KeyRing,
    ctx: &TurnContext,
    epoch: i32,
    via: String,
    uses: &Uses,
    guard_hops: Option<u8>,
    cid: uuid::Uuid,
    ttl: Duration,
    scope: &ScopeClaim,
) -> anyhow::Result<Option<String>> {
    if uses.is_empty() {
        return Ok(None);
    }
    keyring
        .mint_delegation(
            &DelegationClaims { tree: ctx.budget_root().map(|r| r.to_string()), cid: Some(cid.to_string()),
                agent_run: ctx.agent_run().map(|u| u.to_string()),
                guard_hops,
                sub: ctx.principal.0.to_string(),
                via,
                mode: DelegationMode::Turn,
                turn_id: Some(ctx.turn_id.0.clone()),
                channel_instance: Some(ctx.channel_instance.clone()),
                conversation_ref: Some(ctx.conversation_ref.clone()),
                depth: 1,
                epoch: (epoch > 0).then_some(epoch),
                task_id: None,
                scope: scope.clone(),
            },
            ttl,
        )
        .map(Some)
}

/// [`turn_delegation`] for a call of a live turn: opens the call on the turn's in-flight set first and mints the delegation with the
/// call's id. The returned guard must be held until the call ends (its drop is what ends the delegation); it is `None` exactly when no
/// token was minted (a callee without `uses`). A turn that is not live cannot mint: an error, never a token without a call.
#[allow(clippy::too_many_arguments)]
pub(crate) fn guarded_turn_delegation(
    live: &std::sync::Arc<super::live::LiveTurns>,
    keyring: &KeyRing,
    ctx: &TurnContext,
    via: String,
    uses: &Uses,
    guard_hops: Option<u8>,
    ttl: Duration,
    scope: &ScopeClaim,
) -> anyhow::Result<(Option<String>, Option<super::live::CallGuard>)> {
    if uses.is_empty() {
        return Ok((None, None));
    }
    let call = live.open_call(&ctx.turn_id.0).ok_or_else(|| anyhow::anyhow!("the turn is not live: no call to bind a delegation to"))?;
    let token = turn_delegation(keyring, ctx, live.epoch_or_zero(&ctx.turn_id.0), via, uses, guard_hops, call.cid(), ttl, scope)?;
    Ok((token, Some(call)))
}

/// G5c: the delegation of a BACKGROUND tool Job. Task mode (the turn is gone by the time the Job runs), `via =
/// tool:<name>` at depth 1, the task id bound; `epoch: Some(0)` is a placeholder the shape rule requires and job-source
/// admission ignores (a job task has no service principal whose epoch it could track). `ttl` is the effective deadline
/// + 60 s: the Job cannot refresh it, so it lives as long as the task; every request re-checks the row (spec §12).
/// `reporting` (the manifest's `background.reporting`) mints for an empty `uses` too: the Job needs the token for the
/// `tasks/self` routes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn job_task_delegation(
    keyring: &KeyRing,
    ctx: &TurnContext,
    task: TaskId,
    tool: &str,
    uses: &Uses,
    reporting: bool,
    ttl: Duration,
    scope: &ScopeClaim,
) -> anyhow::Result<Option<String>> {
    if uses.is_empty() && !reporting {
        return Ok(None);
    }
    keyring
        .mint_delegation(
            &DelegationClaims { tree: ctx.budget_root().map(|r| r.to_string()), cid: None,
                agent_run: None,
                guard_hops: None,
                sub: ctx.principal.0.to_string(),
                via: format!("tool:{tool}"),
                mode: DelegationMode::Task,
                turn_id: None,
                channel_instance: Some(ctx.channel_instance.clone()),
                conversation_ref: Some(ctx.conversation_ref.clone()),
                depth: 1,
                epoch: Some(0),
                task_id: Some(task.0.to_string()),
                scope: scope.clone(),
            },
            ttl,
        )
        .map(Some)
}

/// The delegation of an `all`-scope guard (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.4): service mode, `sub` the
/// capability's SERVICE principal `svc:<capability>`, `via capability:<capability>`, depth 1, `epoch` that principal's CURRENT
/// `token_epoch` (read at every mint, so a rotation takes effect on the next call and revokes outstanding tokens at the gateway), no
/// turn, channel, conversation or task fields. A mandatory guard never acts as the user it guards. `Ok(None)` when the capability
/// declares no `uses` (no gateway access, as `turn_delegation`); a missing, non-`active` or invalidly named principal is an `Err`
/// (the caller's `skip_row` applies the row's `on_error`). The error text names the capability and the state, never a token.
pub(crate) async fn service_delegation(
    pool: &sqlx::PgPool,
    keyring: &KeyRing,
    capability: &str,
    uses: &Uses,
    guard_hops: Option<u8>,
) -> anyhow::Result<Option<String>> {
    if uses.is_empty() {
        return Ok(None);
    }
    let none = || anyhow::anyhow!("capability {capability} has no service principal (svc:{capability})");
    let id = kubeclaw_store::identity::service_principal_id(pool, capability).await?.ok_or_else(none)?;
    let (status, epoch) = kubeclaw_store::task::service_principal_state(pool, capability).await?.ok_or_else(none)?;
    if status != "active" {
        anyhow::bail!("the service principal svc:{capability} is {status}, not active");
    }
    keyring
        .mint_delegation(
            // A service-mode token never carries a tree (the shape rule refuses it).
            &DelegationClaims { tree: None, cid: None,
                agent_run: None,
                guard_hops,
                sub: id.to_string(),
                via: format!("capability:{capability}"),
                mode: DelegationMode::Service,
                turn_id: None,
                channel_instance: None,
                conversation_ref: None,
                depth: 1,
                epoch: Some(epoch),
                task_id: None,
                // unscoped: service mode
                scope: ScopeClaim::Unscoped,
            },
            crate::capability::delegation_ttl(),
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
            started_via: None,
            kind: crate::turn::TurnKind::Inbound,
            native_identity: None,
            native_message_id: None,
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
            0,
            "capability:x".into(),
            &Uses::default(),
            None,
            uuid::Uuid::new_v4(),
            Duration::from_secs(35),
            &kubeclaw_broker::ScopeClaim::Unscoped,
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
                0,
                "capability:x".into(),
                &uses,
                None,
                uuid::Uuid::new_v4(),
                Duration::from_secs(35),
                &kubeclaw_broker::ScopeClaim::Unscoped,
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
    fn turn_delegation_mints_the_given_cid() {
        let ring = KeyRing::generate("k1");
        let uses = Uses { llm: true, ..Default::default() };
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let cid_of = |cid: uuid::Uuid| {
            let tok = turn_delegation(&ring, &ctx(), 0, "capability:x".into(), &uses, None, cid, Duration::from_secs(35), &kubeclaw_broker::ScopeClaim::Unscoped).unwrap().unwrap();
            ring.verify_delegation(&tok).unwrap().cid
        };
        assert_eq!(cid_of(a), Some(a.to_string()));
        assert_eq!(cid_of(b), Some(b.to_string()));
    }

    /// Every turn-mode mint site takes its call id from an in-flight call guard (`guarded_turn_delegation`): none calls
    /// `turn_delegation` itself, and the one place that does passes the guard's id, never a fresh one.
    #[test]
    fn turn_mode_cids_come_from_a_live_call_guard() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/turn");
        let mut sites = 0;
        let mut files = Vec::new();
        let mut dirs = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") && p.file_name().is_some_and(|n| n != "delegation.rs") {
                    files.push(p);
                }
            }
        }
        for file in files {
            let src = std::fs::read_to_string(&file).unwrap();
            sites += src.matches("delegation::guarded_turn_delegation(").count();
            assert!(!src.contains("delegation::turn_delegation("), "{}: a mint site mints without a call guard", file.display());
        }
        assert_eq!(sites, 3, "the three turn-mode mint sites each open a call guard");
        let src = std::fs::read_to_string(root.join("delegation.rs")).unwrap();
        let prod = &src[..src.find("#[cfg(test)]").unwrap()];
        assert_eq!(prod.matches("turn_delegation(keyring, ctx").count(), 1, "one call, inside the guarded helper");
        assert!(prod.contains("live.open_call(&ctx.turn_id.0)") && prod.contains("call.cid()"));
        assert!(!prod.contains("Uuid::new_v4()"), "a production mint never invents a call id");
    }

    #[test]
    fn the_execution_epoch_rides_in_the_claim_and_zero_is_omitted() {
        let ring = KeyRing::generate("k1");
        let uses = Uses { llm: true, ..Default::default() };
        let epoch_of = |e: i32| {
            let tok = turn_delegation(&ring, &ctx(), e, "capability:x".into(), &uses, None, uuid::Uuid::new_v4(), Duration::from_secs(35), &kubeclaw_broker::ScopeClaim::Unscoped).unwrap().unwrap();
            ring.verify_delegation(&tok).unwrap().epoch
        };
        assert_eq!(epoch_of(0), None, "a first execution mints no epoch claim");
        assert_eq!(epoch_of(3), Some(3), "a re-execution's token names its epoch");
    }

    #[test]
    fn a_run_context_mints_the_run_claim_and_a_parent_turn_does_not() {
        let ring = KeyRing::generate("k1");
        let uses = Uses { llm: true, ..Default::default() };
        let mint = |ctx: &TurnContext| {
            let tok = turn_delegation(&ring, ctx, 0, "capability:x".into(), &uses, None, uuid::Uuid::new_v4(), Duration::from_secs(35), &kubeclaw_broker::ScopeClaim::Unscoped).unwrap().unwrap();
            ring.verify_delegation(&tok).unwrap().agent_run
        };
        let run = uuid::Uuid::new_v4();
        let mut inner = ctx();
        inner.kind = crate::turn::TurnKind::AgentRun { run, user_present: false, depth: 0, nest: false, scope_task: None, budget_root: None };
        assert_eq!(mint(&inner), Some(run.to_string()));
        assert_eq!(mint(&ctx()), None, "the parent turn's token carries no run");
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
                Duration::from_secs(60),
                &kubeclaw_broker::ScopeClaim::Unscoped,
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
            let tok = job_task_delegation(&ring, &ctx, task, "scan", &uses, false, ttl, &kubeclaw_broker::ScopeClaim::Unscoped)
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
            job_task_delegation(&ring, &bad, task, "scan", &uses, false, Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped).is_err()
        );
    }

    fn budgeted_ctx(root: Option<uuid::Uuid>) -> TurnContext {
        let mut c = ctx();
        c.kind = crate::turn::TurnKind::AgentRun { run: uuid::Uuid::new_v4(), user_present: false, depth: 0, nest: false, scope_task: None, budget_root: root };
        c
    }

    #[test]
    fn turn_delegation_mints_tree_from_the_budget_root() {
        let ring = KeyRing::generate("k1");
        let uses = Uses { llm: true, ..Default::default() };
        let tree_of = |ctx: &TurnContext| {
            let tok = turn_delegation(&ring, ctx, 0, "capability:x".into(), &uses, None, uuid::Uuid::new_v4(), Duration::from_secs(35), &kubeclaw_broker::ScopeClaim::Unscoped).unwrap().unwrap();
            ring.verify_delegation(&tok).unwrap().tree
        };
        let root = uuid::Uuid::new_v4();
        assert_eq!(tree_of(&budgeted_ctx(Some(root))), Some(root.to_string()));
        assert_eq!(tree_of(&budgeted_ctx(None)), None, "an unbudgeted run mints no tree");
        assert_eq!(tree_of(&ctx()), None, "a plain turn mints no tree");
    }

    #[test]
    fn job_task_delegation_mints_tree_from_the_budget_root() {
        use kubeclaw_store::task::TaskId;
        let ring = KeyRing::generate("k1");
        let uses = Uses { llm: true, ..Default::default() };
        let tree_of = |ctx: &TurnContext| {
            let tok = job_task_delegation(&ring, ctx, TaskId(uuid::Uuid::new_v4()), "scan", &uses, false, Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped).unwrap().unwrap();
            ring.verify_delegation(&tok).unwrap().tree
        };
        let root = uuid::Uuid::new_v4();
        assert_eq!(tree_of(&budgeted_ctx(Some(root))), Some(root.to_string()));
        assert_eq!(tree_of(&budgeted_ctx(None)), None);
        assert_eq!(tree_of(&ctx()), None);
    }

    #[test]
    fn reporting_mints_the_task_delegation_for_an_empty_uses_and_a_plain_empty_uses_still_gets_none() {
        use kubeclaw_store::task::TaskId;
        let ring = KeyRing::generate("k1");
        let ctx = ctx();
        let task = TaskId(uuid::Uuid::new_v4());
        let ttl = Duration::from_secs(3600) + crate::config::BACKGROUND_TOKEN_SLACK;
        assert_eq!(job_task_delegation(&ring, &ctx, task, "scan", &Uses::default(), false, ttl, &kubeclaw_broker::ScopeClaim::Unscoped).unwrap(), None);
        let tok = job_task_delegation(&ring, &ctx, task, "scan", &Uses::default(), true, ttl, &kubeclaw_broker::ScopeClaim::Unscoped)
            .unwrap()
            .expect("reporting alone mints");
        let c = ring.verify_delegation(&tok).unwrap();
        assert_eq!((c.mode, c.via.as_str(), c.depth, c.epoch), (kubeclaw_broker::DelegationMode::Task, "tool:scan", 1, Some(0)));
        assert_eq!(c.task_id, Some(task.0.to_string()));
        assert_eq!((c.channel_instance.as_deref(), c.conversation_ref.as_deref()), (Some("chan-1"), Some("conv-1")));
    }
}

#[cfg(test)]
mod service_tests {
    use super::*;
    use kubeclaw_store::registry::Uses;

    fn uses_llm() -> Uses {
        Uses { llm: true, ..Default::default() }
    }

    async fn svc(pool: &sqlx::PgPool, capability: &str, status: &str) -> uuid::Uuid {
        sqlx::query_scalar(r#"INSERT INTO "user" (username, kind, status) VALUES ($1, 'service', $2) RETURNING id"#)
            .bind(format!("svc:{capability}"))
            .bind(status)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn exp_of(token: &str) -> i64 {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        let payload = URL_SAFE_NO_PAD.decode(token.split('.').nth(1).unwrap()).unwrap();
        serde_json::from_slice::<serde_json::Value>(&payload).unwrap()["exp"].as_i64().unwrap()
    }

    #[tokio::test]
    async fn service_delegation_has_the_service_shape() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let ring = KeyRing::generate("k1");
        let id = svc(&pool, "guard", "active").await;
        sqlx::query(r#"UPDATE "user" SET token_epoch = 4 WHERE id = $1"#).bind(id).execute(&pool).await.unwrap();
        let tok = service_delegation(&pool, &ring, "guard", &uses_llm(), None).await.unwrap().expect("non-empty uses -> a token");
        // verify_delegation applies check_delegation_shape: a service token without an epoch, or with turn fields, would not verify
        let c = ring.verify_delegation(&tok).unwrap();
        assert_eq!(c.mode, DelegationMode::Service);
        assert_eq!(c.sub, id.to_string(), "the SERVICE principal, never a user");
        assert_eq!(c.via, "capability:guard");
        assert_eq!((c.depth, c.epoch), (1, Some(4)), "the principal's CURRENT token_epoch");
        assert!(c.turn_id.is_none() && c.channel_instance.is_none() && c.conversation_ref.is_none() && c.task_id.is_none());
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let ttl = exp_of(&tok) - now;
        assert!((120..=126).contains(&ttl), "ttl is delegation_ttl() (125 s), got {ttl}");
    }

    #[tokio::test]
    async fn service_delegation_is_none_without_uses_even_with_no_principal() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let ring = KeyRing::generate("k1");
        assert_eq!(service_delegation(&pool, &ring, "ghost", &Uses::default(), None).await.unwrap(), None, "empty uses needs no principal");
        assert!(service_delegation(&pool, &ring, "ghost", &uses_llm(), None).await.is_err(), "control: the same capability with uses needs one");
    }

    #[tokio::test]
    async fn service_delegation_errs_for_a_missing_or_disabled_principal() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let ring = KeyRing::generate("k1");
        let e = service_delegation(&pool, &ring, "g", &uses_llm(), None).await.unwrap_err();
        assert!(e.to_string().contains("no service principal"), "{e}");
        let id = svc(&pool, "g", "disabled").await;
        let e = service_delegation(&pool, &ring, "g", &uses_llm(), None).await.unwrap_err();
        assert!(e.to_string().contains("disabled"), "{e}");
        sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#).bind(id).execute(&pool).await.unwrap();
        assert!(service_delegation(&pool, &ring, "g", &uses_llm(), None).await.unwrap().is_some(), "positive control: active mints");
    }

    #[tokio::test]
    async fn a_service_delegation_minted_before_a_rotation_carries_the_old_epoch() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let ring = KeyRing::generate("k1");
        svc(&pool, "g", "active").await;
        let before = service_delegation(&pool, &ring, "g", &uses_llm(), None).await.unwrap().unwrap();
        kubeclaw_store::identity::rotate_service_token_epoch(&pool, "g").await.unwrap().expect("rotated");
        let after = service_delegation(&pool, &ring, "g", &uses_llm(), None).await.unwrap().unwrap();
        assert_eq!(ring.verify_delegation(&before).unwrap().epoch, Some(0), "the old token keeps the old epoch (the gateway refuses it)");
        assert_eq!(ring.verify_delegation(&after).unwrap().epoch, Some(1), "a fresh mint reads the epoch again, so the next call works");
    }

    #[tokio::test]
    async fn service_delegation_errs_for_an_invalid_capability_name() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let ring = KeyRing::generate("k1");
        assert!(service_delegation(&pool, &ring, "Bad Name!", &uses_llm(), None).await.is_err());
    }
}
