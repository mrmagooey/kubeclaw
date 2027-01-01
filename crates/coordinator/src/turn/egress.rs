//! Egress attribution of tool Jobs (docs/specs/2026-12-09-v2-egress-visibility.md V6): the Job's id is fixed and its `egress_workload`
//! row is committed BEFORE the Job is created, so every broker event carrying that id as its token workload can be attributed to the
//! user, turn, call and tool. The same row is the registry of live Jobs the broker checks every Job token against, so a registration
//! that does not succeed (an erased user, a fenced turn, a store error, an id whose row already ended) refuses the call: no Job and no
//! token exist for it.

use super::{TurnContext, TurnDeps};
use crate::jobs::ToolInvocation;
use kubeclaw_store::egress::{register_live_workload, RegisterOutcome, Workload};
use uuid::Uuid;

/// Why a Job could not be registered; the caller starts nothing and returns [`refusal_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegisterRefusal {
    ErasedPrincipal,
    FencedTurn,
    /// The store failed, or the id belongs to a row that already ended.
    Store,
}

/// The model-visible reason a registration failed.
pub(crate) const JOB_NOT_REGISTERED: &str = "the job could not be registered";

/// The whole model-visible text of a refused foreground call.
pub(crate) fn refusal_text(tool: &str) -> String {
    format!("tool {tool} could not be run: {JOB_NOT_REGISTERED}")
}

/// Gives `inv` a Job id (keeping one a volume acquisition already set) and registers it for `tool`.
pub(crate) async fn register_job(
    deps: &TurnDeps,
    ctx: &TurnContext,
    tool: &str,
    call_id: Option<&str>,
    inv: &mut ToolInvocation,
) -> Result<(), RegisterRefusal> {
    let job_id = *inv.job_id.get_or_insert_with(Uuid::new_v4);
    register(deps, ctx, tool, call_id, job_id, None).await
}

/// Registers a background task, whose broker token's workload is the task id.
pub(crate) async fn register_task(
    deps: &TurnDeps,
    ctx: &TurnContext,
    tool: &str,
    task_id: Uuid,
) -> Result<(), RegisterRefusal> {
    register(deps, ctx, tool, None, task_id, Some(task_id)).await
}

async fn register(
    deps: &TurnDeps,
    ctx: &TurnContext,
    tool: &str,
    call_id: Option<&str>,
    job_id: Uuid,
    task_id: Option<Uuid>,
) -> Result<(), RegisterRefusal> {
    let w = Workload {
        job_id,
        principal: ctx.principal.0,
        turn_id: Some(ctx.turn_id.0.clone()),
        call_id: call_id.map(str::to_string),
        tool: Some(tool.to_string()),
        task_id,
        agent_run_id: ctx.agent_run(),
    };
    // Owner admission before the registration (and so before the Job it names): a fenced turn registers nothing.
    if super::durable::admit(deps, ctx).is_err() {
        tracing::info!(turn_id = %ctx.turn_id.0, tool, job = %job_id, "job not registered: the turn is fenced");
        return Err(RegisterRefusal::FencedTurn);
    }
    match register_live_workload(&deps.pool, &w).await {
        Ok(RegisterOutcome::Live) => Ok(()),
        Ok(RegisterOutcome::ErasedPrincipal) => {
            tracing::info!(tool, job = %job_id, "job not registered: the user is erased");
            Err(RegisterRefusal::ErasedPrincipal)
        }
        Ok(RegisterOutcome::Ended) => {
            tracing::warn!(tool, job = %job_id, "job not registered: the id belongs to a job that already ended");
            Err(RegisterRefusal::Store)
        }
        Err(e) => {
            crate::gateway::metrics::registration_failed();
            tracing::warn!(error = ?e, tool, job = %job_id, "registering the job failed; it is not started");
            Err(RegisterRefusal::Store)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::claims_site_tests::{ctx_for, deps};
    use kubeclaw_broker::KeyRing;
    use kubeclaw_test_support::fixtures::insert_user;

    fn invocation() -> ToolInvocation {
        ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: "t".into(),
            arguments: serde_json::json!({}),
            turn_id: "t".into(),
            workspace: "/workspace/t".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        }
    }

    async fn live_rows(pool: &sqlx::PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM egress_workload")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Each way a registration fails is a refusal and leaves no row; the one that works registers a live row.
    #[tokio::test]
    async fn an_erased_principal_or_a_fenced_turn_or_a_store_error_refuses_the_registration() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let ring = KeyRing::generate("k1");
        let d = deps(&pool, &ring);
        let user = insert_user(&pool, "u", None, "active").await;
        // Positive control.
        let mut inv = invocation();
        assert_eq!(
            register_job(&d, &ctx_for(user), "t", Some("c1"), &mut inv).await,
            Ok(())
        );
        assert!(inv.job_id.is_some());
        assert_eq!(live_rows(&pool).await, 1);
        // An erased user.
        let erased = insert_user(&pool, "gone", None, "active").await;
        sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE id = $1"#)
            .bind(erased)
            .execute(&pool)
            .await
            .unwrap();
        let mut inv = invocation();
        assert_eq!(
            register_job(&d, &ctx_for(erased), "t", None, &mut inv).await,
            Err(RegisterRefusal::ErasedPrincipal)
        );
        assert_eq!(
            register_task(&d, &ctx_for(erased), "t", uuid::Uuid::new_v4()).await,
            Err(RegisterRefusal::ErasedPrincipal)
        );
        // A fenced turn.
        let ctx = ctx_for(user);
        let live = d
            .live_turns
            .register(&ctx.turn_id.0, ctx.principal, 0, 1)
            .unwrap();
        assert!(d.live_turns.fence_turn(&ctx.turn_id.0));
        let mut inv = invocation();
        assert_eq!(
            register_job(&d, &ctx, "t", None, &mut inv).await,
            Err(RegisterRefusal::FencedTurn)
        );
        assert_eq!(live_rows(&pool).await, 1, "a refusal writes no row");
        drop(live);
        // A store error.
        sqlx::query("ALTER TABLE egress_workload RENAME TO egress_workload_gone")
            .execute(&pool)
            .await
            .unwrap();
        let mut inv = invocation();
        assert_eq!(
            register_job(&d, &ctx_for(user), "t", None, &mut inv).await,
            Err(RegisterRefusal::Store)
        );
    }

    /// A Job id whose row already ended (a retried start, a replayed id) is refused, never given a token the broker would call ended.
    #[tokio::test]
    async fn a_reused_job_id_whose_row_ended_is_refused() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let ring = KeyRing::generate("k1");
        let d = deps(&pool, &ring);
        let user = insert_user(&pool, "u", None, "active").await;
        let mut inv = invocation();
        assert_eq!(
            register_job(&d, &ctx_for(user), "t", None, &mut inv).await,
            Ok(())
        );
        let id = inv.job_id.unwrap();
        // The same id again while live registers (an idempotent retry); once it ended it is refused.
        let mut again = invocation();
        again.job_id = Some(id);
        assert_eq!(
            register_job(&d, &ctx_for(user), "t", None, &mut again).await,
            Ok(())
        );
        sqlx::query("UPDATE egress_workload SET ended_at = now() WHERE job_id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let mut again = invocation();
        again.job_id = Some(id);
        assert_eq!(
            register_job(&d, &ctx_for(user), "t", None, &mut again).await,
            Err(RegisterRefusal::Store)
        );
        assert_eq!(
            register_task(&d, &ctx_for(user), "t", id).await,
            Err(RegisterRefusal::Store)
        );
    }

    #[test]
    fn the_refusal_text_is_fixed() {
        assert_eq!(JOB_NOT_REGISTERED, "the job could not be registered");
        assert_eq!(
            refusal_text("scan"),
            "tool scan could not be run: the job could not be registered"
        );
    }
}
