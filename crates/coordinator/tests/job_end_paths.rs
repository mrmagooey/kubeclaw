//! A background Job's registry row ends with its task: every store statement that moves a `job` task out of `running` ends the
//! row in the same statement or transaction, and the reaper ends it again before it deletes the Job. The foreground guard's
//! own tests live next to the guard.
mod common;

use common::*;
use kubeclaw_coordinator::config::{BackgroundConfig, CoordinatorMode};
use kubeclaw_coordinator::jobs::fake::FakeDelete;
use kubeclaw_coordinator::jobs::{
    BgObservation, JobResult, ToolJobList, ToolJobPhase, ToolJobState,
};
use kubeclaw_coordinator::leader::LeaderGate;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::singletons::Singletons;
use kubeclaw_coordinator::task::background::{self, BackgroundJobs};
use kubeclaw_coordinator::task::job_registry_sweep::{self, SweepReport};
use kubeclaw_coordinator::turn::dead_owner::NoProbe;
use kubeclaw_coordinator::{FakeCapability, FakeJobRunner, TurnDeps};
use kubeclaw_store::egress::{register_live_workload, RegisterOutcome, Workload};
use kubeclaw_store::task::{self, CancelTaskOutcome, TaskRow, TaskStatus};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    fake: Arc<FakeJobRunner>,
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_background_tool(&pool, "slow", 3600, json!({})).await;
    grant_both(&pool, &t.principal, "chan-1", "tool:slow").await;
    W {
        pool,
        _g: g,
        principal: t.principal,
        fake: Arc::new(FakeJobRunner::new(HashMap::new())),
    }
}

/// A running `job` task of `tool` with its live registry row (the row a background start writes: the Job id is the task id).
async fn live_job(w: &W, conv: &str, tool: &str) -> TaskRow {
    let row = create_job_row(&w.pool, w.principal, "chan-1", conv, tool, None).await;
    let outcome = register_live_workload(
        &w.pool,
        &Workload {
            job_id: row.id.0,
            principal: w.principal.0,
            turn_id: Some("turn-0".into()),
            call_id: None,
            tool: Some(tool.into()),
            task_id: Some(row.id.0),
            agent_run_id: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome, RegisterOutcome::Live);
    assert!(is_live(&w.pool, row.id.0).await);
    row
}

async fn is_live(pool: &PgPool, job: Uuid) -> bool {
    sqlx::query_scalar("SELECT ended_at IS NULL FROM egress_workload WHERE job_id = $1")
        .bind(job)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn status_of(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM task WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The row ended, and an unrelated live Job's row did not.
async fn assert_only_ended(w: &W, ended: &TaskRow, bystander: &TaskRow) {
    assert!(
        !is_live(&w.pool, ended.id.0).await,
        "the ended task's row is still live"
    );
    assert!(
        is_live(&w.pool, bystander.id.0).await,
        "another task's row must stay live"
    );
    assert_eq!(status_of(&w.pool, bystander.id.0).await, "running");
}

fn done() -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": "ok"}], "isError": false}))
}

#[tokio::test]
async fn completion_ends_the_row() {
    let w = world().await;
    let (a, b) = (
        live_job(&w, "c1", "slow").await,
        live_job(&w, "c2", "slow").await,
    );
    let content = json!([{"type": "text", "text": "done"}]);
    let out = task::complete_task(
        &w.pool,
        "job",
        "slow",
        &a.external_id,
        &content,
        false,
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    assert!(matches!(out, task::CompleteOutcome::Completed(_)));
    assert_only_ended(&w, &a, &b).await;
}

#[tokio::test]
async fn a_completion_past_the_deadline_ends_the_row() {
    let w = world().await;
    let (a, b) = (
        live_job(&w, "c1", "slow").await,
        live_job(&w, "c2", "slow").await,
    );
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(a.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let content = json!([{"type": "text", "text": "late"}]);
    let out = task::complete_task(
        &w.pool,
        "job",
        "slow",
        &a.external_id,
        &content,
        false,
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    assert!(matches!(out, task::CompleteOutcome::NotRunning));
    assert_eq!(status_of(&w.pool, a.id.0).await, "timed_out");
    assert_only_ended(&w, &a, &b).await;
}

#[tokio::test]
async fn the_supervisor_finishing_a_job_ends_the_row() {
    let w = world().await;
    let me = Uuid::new_v4();
    let (a, b) = (
        live_job(&w, "c1", "slow").await,
        live_job(&w, "c2", "slow").await,
    );
    w.fake.script_observations(
        a.id,
        vec![Ok(BgObservation::Finished {
            exit_code: 0,
            reason: Some("Completed".into()),
            fed: true,
        })],
    );
    w.fake.script_collect(a.id, vec![Ok(done())]);
    let d = leader(&w, me);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let r = background::reconcile_until(&d, deadline).await.unwrap();
    assert_eq!(r.completed, 1, "{r:?}");
    assert_eq!(status_of(&w.pool, a.id.0).await, "completed");
    assert!(!is_live(&w.pool, a.id.0).await);
    let _ = b;
}

#[tokio::test]
async fn a_user_cancel_ends_the_row() {
    let w = world().await;
    let (a, b) = (
        live_job(&w, "c1", "slow").await,
        live_job(&w, "c2", "slow").await,
    );
    let out = task::cancel_owned_task(&w.pool, w.principal, "chan-1", "c1", a.id)
        .await
        .unwrap();
    assert_eq!(out, CancelTaskOutcome::Cancelled);
    assert_only_ended(&w, &a, &b).await;
}

#[tokio::test]
async fn an_admin_cancel_ends_the_row() {
    let w = world().await;
    let (a, b) = (
        live_job(&w, "c1", "slow").await,
        live_job(&w, "c2", "slow").await,
    );
    let out = task::admin_cancel_task(&w.pool, a.id, w.principal)
        .await
        .unwrap();
    assert_eq!(out, CancelTaskOutcome::Cancelled);
    assert_only_ended(&w, &a, &b).await;
}

#[tokio::test]
async fn a_labelled_cancel_ends_the_row() {
    let w = world().await;
    let (a, b) = (
        live_job(&w, "c1", "slow").await,
        live_job(&w, "c2", "slow").await,
    );
    let out = task::cancel_task_labelled(
        &w.pool,
        a.id,
        w.principal,
        "capability:echo",
        "capability:echo",
    )
    .await
    .unwrap();
    assert_eq!(out, CancelTaskOutcome::Cancelled);
    assert_only_ended(&w, &a, &b).await;
}

#[tokio::test]
async fn a_system_cancel_ends_the_row() {
    let w = world().await;
    let (a, b) = (
        live_job(&w, "c1", "slow").await,
        live_job(&w, "c2", "slow").await,
    );
    assert!(
        task::cancel_task_system(&w.pool, a.id, "agent_start_failed")
            .await
            .unwrap()
    );
    assert_only_ended(&w, &a, &b).await;
    // Nothing running any more: a second call moves nothing and still reports it.
    assert!(
        !task::cancel_task_system(&w.pool, a.id, "agent_start_failed")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_disabled_principal_ends_the_rows_of_its_jobs() {
    let w = world().await;
    let (a, b) = (
        live_job(&w, "c1", "slow").await,
        live_job(&w, "c2", "slow").await,
    );
    let bob = insert_user(&w.pool, "bob").await;
    let theirs = create_job_row(&w.pool, bob, "chan-1", "c3", "slow", None).await;
    register_live_workload(
        &w.pool,
        &Workload {
            job_id: theirs.id.0,
            principal: bob.0,
            turn_id: None,
            call_id: None,
            tool: Some("slow".into()),
            task_id: Some(theirs.id.0),
            agent_run_id: None,
        },
    )
    .await
    .unwrap();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(bob.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        task::cancel_disabled_principal_jobs(&w.pool, 100)
            .await
            .unwrap(),
        1
    );
    assert!(!is_live(&w.pool, theirs.id.0).await);
    assert!(is_live(&w.pool, a.id.0).await && is_live(&w.pool, b.id.0).await);
}

#[tokio::test]
async fn a_removed_tool_ends_the_rows_of_its_jobs() {
    let w = world().await;
    insert_background_tool(&w.pool, "gone", 3600, json!({})).await;
    let (keep, gone) = (
        live_job(&w, "c1", "slow").await,
        live_job(&w, "c2", "gone").await,
    );
    sqlx::query("DELETE FROM tool_manifest WHERE name = 'gone'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(task::cancel_removed_tools(&w.pool, 100).await.unwrap(), 1);
    assert_only_ended(&w, &gone, &keep).await;
}

#[tokio::test]
async fn a_deadline_timeout_ends_the_row() {
    let w = world().await;
    let (a, b) = (
        live_job(&w, "c1", "slow").await,
        live_job(&w, "c2", "slow").await,
    );
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(a.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let ids = task::timeout_overdue(&w.pool, 100).await.unwrap();
    assert_eq!(ids, vec![a.id]);
    assert_eq!(
        TaskStatus::parse(&status_of(&w.pool, a.id.0).await),
        Some(TaskStatus::TimedOut)
    );
    assert_only_ended(&w, &a, &b).await;
}

#[tokio::test]
async fn a_batch_never_ends_more_than_the_statement_bound() {
    let w = world().await;
    let bound = kubeclaw_store::egress::MAX_END_BATCH;
    // A principal runs at most 20 tasks at once, so the rows are spread over several principals.
    let mut made = 0;
    let mut user = 0;
    while made <= bound {
        let p = insert_user(&w.pool, &format!("batch{user}")).await;
        user += 1;
        for _ in 0..20.min(bound + 1 - made) {
            let row = create_job_row(&w.pool, p, "chan-1", &format!("c{made}"), "slow", None).await;
            assert_eq!(row.status, TaskStatus::Running);
            made += 1;
        }
    }
    sqlx::query(
        "INSERT INTO egress_workload (job_id, principal, tool, task_id) SELECT id, principal, capability, id FROM task WHERE source = 'job'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second'")
        .execute(&w.pool)
        .await
        .unwrap();
    let ids = task::timeout_overdue(&w.pool, 10_000).await.unwrap();
    assert_eq!(ids.len(), bound, "one statement moves at most the bound");
    let live: i64 =
        sqlx::query_scalar("SELECT count(*) FROM egress_workload WHERE ended_at IS NULL")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(live, 1, "exactly the one task left running keeps its row");
    let running: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE status = 'running'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(running, 1);
}

fn leader(w: &W, me: Uuid) -> TurnDeps {
    gated(w, me, LeaderGate::always())
}

fn gated(w: &W, me: Uuid, gate: LeaderGate) -> TurnDeps {
    gated_with(w, me, gate, BackgroundConfig::default().start_seconds)
}

fn gated_with(w: &W, me: Uuid, gate: LeaderGate, start_seconds: u64) -> TurnDeps {
    let mut d = rich_deps(
        w.pool.clone(),
        Arc::new(FakeLlm::scripted(vec![])),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    d.jobs = w.fake.clone();
    d.background = Arc::new(
        BackgroundJobs::new(BackgroundConfig {
            poll_interval: Duration::from_millis(10),
            start_seconds,
            ..BackgroundConfig::default()
        })
        .with_instance_id(me)
        .with_singletons(Singletons::new(
            gate,
            CoordinatorMode::Active,
            Arc::new(NoProbe),
        )),
    );
    d
}

#[tokio::test]
async fn reap_until_ends_the_row_even_when_delete_background_fails() {
    let w = world().await;
    let a = live_job(&w, "c1", "slow").await;
    // A task that is already terminal while its row is still live (the row was written after the task ended).
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:x', cancel_reason = 'x' WHERE id = $1")
        .bind(a.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(is_live(&w.pool, a.id.0).await);
    w.fake
        .script_delete(a.id, vec![FakeDelete::Error("apiserver down".into())]);
    let d = leader(&w, Uuid::new_v4());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let report = background::reap_until(&d, deadline).await.unwrap();
    assert_eq!(
        (report.reaped, report.failed),
        (0, 1),
        "the delete failed and is retried next tick"
    );
    assert_eq!(w.fake.deleted(), vec![a.id], "the delete was attempted");
    assert!(
        !is_live(&w.pool, a.id.0).await,
        "the row ended before the delete, whatever its outcome"
    );
}

// ---- the leader sweep ----

/// Makes the row `secs` old.
async fn age(w: &W, job: Uuid, secs: i64) {
    sqlx::query("UPDATE egress_workload SET created_at = now() - make_interval(secs => $2) WHERE job_id = $1")
        .bind(job)
        .bind(secs as f64)
        .execute(&w.pool)
        .await
        .unwrap();
}

async fn end_task(w: &W, id: Uuid) {
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:x', cancel_reason = 'x' WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
}

fn listing(complete: bool, jobs: &[(Uuid, ToolJobPhase)]) -> Option<ToolJobList> {
    Some(ToolJobList {
        complete,
        jobs: jobs
            .iter()
            .map(|&(job_id, state)| ToolJobState { job_id, state })
            .collect(),
    })
}

async fn sweep(w: &W) -> SweepReport {
    job_registry_sweep::sweep_once(&Arc::new(leader(w, Uuid::new_v4())))
        .await
        .unwrap()
}

#[tokio::test]
async fn sweep_ends_a_row_whose_task_is_terminal_or_gone() {
    let w = world().await;
    let finished = live_job(&w, "c1", "slow").await;
    let gone = live_job(&w, "c2", "slow").await;
    let running = live_job(&w, "c3", "slow").await;
    let young = live_job(&w, "c4", "slow").await;
    end_task(&w, finished.id.0).await;
    end_task(&w, young.id.0).await;
    sqlx::query("DELETE FROM task WHERE id = $1")
        .bind(gone.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    for t in [&finished, &gone, &running] {
        age(&w, t.id.0, 120).await;
    }
    // The Job list is not needed for this rule: an unreadable one changes nothing here.
    w.fake
        .set_tool_jobs(listing(true, &[(running.id.0, ToolJobPhase::Active)]));
    let report = sweep(&w).await;
    assert_eq!(
        report,
        SweepReport {
            ended_task: 2,
            ..SweepReport::default()
        }
    );
    assert!(!is_live(&w.pool, finished.id.0).await && !is_live(&w.pool, gone.id.0).await);
    assert!(
        is_live(&w.pool, running.id.0).await,
        "a running task keeps its row"
    );
    assert!(
        is_live(&w.pool, young.id.0).await,
        "a row under a minute old is never judged"
    );
}

#[tokio::test]
async fn sweep_ends_a_row_whose_job_is_finished_or_deleting() {
    let w = world().await;
    let done = live_job(&w, "c1", "slow").await;
    let deleting = live_job(&w, "c2", "slow").await;
    let active = live_job(&w, "c3", "slow").await;
    for t in [&done, &deleting, &active] {
        age(&w, t.id.0, 120).await;
    }
    w.fake.set_tool_jobs(listing(
        true,
        &[
            (done.id.0, ToolJobPhase::Finished),
            (deleting.id.0, ToolJobPhase::Deleting),
            (active.id.0, ToolJobPhase::Active),
        ],
    ));
    let report = sweep(&w).await;
    assert_eq!(
        report,
        SweepReport {
            ended_finished: 2,
            ..SweepReport::default()
        }
    );
    assert!(is_live(&w.pool, active.id.0).await);
}

#[tokio::test]
async fn sweep_ends_a_row_with_no_job_past_600_s_only_when_the_list_is_complete() {
    let w = world().await;
    let old = live_job(&w, "c1", "slow").await;
    let recent = live_job(&w, "c2", "slow").await;
    age(&w, old.id.0, 700).await;
    age(&w, recent.id.0, 300).await;
    let finished = live_job(&w, "c3", "slow").await;
    age(&w, finished.id.0, 300).await;
    w.fake
        .set_tool_jobs(listing(false, &[(finished.id.0, ToolJobPhase::Finished)]));
    assert_eq!(
        sweep(&w).await,
        SweepReport::default(),
        "an incomplete list proves nothing"
    );
    assert!(is_live(&w.pool, finished.id.0).await);
    assert!(is_live(&w.pool, old.id.0).await);
    w.fake
        .set_tool_jobs(listing(true, &[(finished.id.0, ToolJobPhase::Active)]));
    let report = sweep(&w).await;
    assert_eq!(
        report,
        SweepReport {
            ended_orphan: 1,
            ..SweepReport::default()
        }
    );
    assert!(!is_live(&w.pool, old.id.0).await);
    assert!(
        is_live(&w.pool, recent.id.0).await,
        "a row under 600 s old may still be waiting for its Job"
    );
}

#[tokio::test]
async fn sweep_ends_a_foreground_row_left_before_its_guard_existed() {
    let w = world().await;
    let job = Uuid::new_v4();
    register_live_workload(
        &w.pool,
        &Workload {
            job_id: job,
            principal: w.principal.0,
            turn_id: Some("t".into()),
            call_id: None,
            tool: Some("slow".into()),
            task_id: None,
            agent_run_id: None,
        },
    )
    .await
    .unwrap();
    age(&w, job, 700).await;
    w.fake.set_tool_jobs(listing(true, &[]));
    assert_eq!(sweep(&w).await.ended_orphan, 1);
    assert!(!is_live(&w.pool, job).await);
}

#[tokio::test]
async fn the_sweep_lists_the_jobs_only_when_a_row_needs_the_job_state_rules() {
    let w = world().await;
    // No live row at all, and a row that is too young to be judged: neither needs the list.
    assert_eq!(sweep(&w).await, SweepReport::default());
    let young = live_job(&w, "c1", "slow").await;
    age(&w, young.id.0, 10).await;
    assert_eq!(sweep(&w).await, SweepReport::default());
    // A row whose task is over is ended by rule (a) alone.
    let over = live_job(&w, "c2", "slow").await;
    end_task(&w, over.id.0).await;
    age(&w, over.id.0, 900).await;
    assert_eq!(sweep(&w).await.ended_task, 1);
    assert_eq!(w.fake.tool_jobs_calls(), 0, "nothing needed the Job list");
    // A row with a running task is a candidate for rules (b) and (c): the list is read, once.
    let running = live_job(&w, "c3", "slow").await;
    age(&w, running.id.0, 900).await;
    w.fake
        .set_tool_jobs(listing(true, &[(running.id.0, ToolJobPhase::Active)]));
    assert_eq!(sweep(&w).await, SweepReport::default());
    assert_eq!(w.fake.tool_jobs_calls(), 1);
}

#[tokio::test]
async fn sweep_does_nothing_on_a_job_list_error() {
    let w = world().await;
    let finished = live_job(&w, "c1", "slow").await;
    let orphan = live_job(&w, "c2", "slow").await;
    let running = live_job(&w, "c3", "slow").await;
    end_task(&w, finished.id.0).await;
    for t in [&finished, &orphan, &running] {
        age(&w, t.id.0, 900).await;
    }
    w.fake.set_tool_jobs(None);
    let report = sweep(&w).await;
    assert_eq!(
        report,
        SweepReport {
            ended_task: 1,
            ..SweepReport::default()
        },
        "rule a still runs; b and c do not"
    );
    assert!(is_live(&w.pool, orphan.id.0).await && is_live(&w.pool, running.id.0).await);
}

#[tokio::test]
async fn a_row_older_than_the_longest_token_ends_whatever_the_cluster_says() {
    let w = world().await;
    let expired = live_job(&w, "c1", "slow").await;
    let nearly = live_job(&w, "c2", "slow").await;
    age(&w, expired.id.0, 604_861).await;
    age(&w, nearly.id.0, 604_800).await;
    // The Job list is unreadable and the task is running: only the age rule can end it.
    w.fake.set_tool_jobs(None);
    let report = sweep(&w).await;
    assert_eq!(
        report,
        SweepReport {
            ended_expired: 1,
            ..SweepReport::default()
        }
    );
    assert!(!is_live(&w.pool, expired.id.0).await);
    assert!(is_live(&w.pool, nearly.id.0).await);
}

#[tokio::test]
async fn a_follower_does_nothing_and_consumes_no_timer() {
    let w = world().await;
    let row = live_job(&w, "c1", "slow").await;
    end_task(&w, row.id.0).await;
    age(&w, row.id.0, 900).await;
    let d = Arc::new(gated(&w, Uuid::new_v4(), LeaderGate::follower()));
    job_registry_sweep::tick(&d).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        is_live(&w.pool, row.id.0).await,
        "a follower never ends a row"
    );
    assert_eq!(
        job_registry_sweep::sweep_once(&d).await.unwrap(),
        SweepReport::default(),
        "nor does a direct sweep"
    );
    assert!(is_live(&w.pool, row.id.0).await);
    assert!(
        d.background
            .job_registry_sweep_due(job_registry_sweep::EVERY),
        "the follower's timer is untouched"
    );
}

#[tokio::test]
async fn the_leader_tick_sweeps_once_per_period() {
    let w = world().await;
    let row = live_job(&w, "c1", "slow").await;
    end_task(&w, row.id.0).await;
    age(&w, row.id.0, 900).await;
    let d = Arc::new(leader(&w, Uuid::new_v4()));
    job_registry_sweep::tick(&d).await;
    for _ in 0..100 {
        if !is_live(&w.pool, row.id.0).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!is_live(&w.pool, row.id.0).await);
    assert!(
        !d.background
            .job_registry_sweep_due(job_registry_sweep::EVERY),
        "the timer was consumed"
    );
}

#[tokio::test]
async fn sweep_respects_the_500_row_statement_bound() {
    let w = world().await;
    sqlx::query("CREATE TABLE stmt_log (n bigint)")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE FUNCTION log_stmt() RETURNS trigger AS $$ BEGIN INSERT INTO stmt_log SELECT count(*) FROM changed; RETURN NULL; END $$ LANGUAGE plpgsql",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER log_stmt AFTER UPDATE ON egress_workload REFERENCING NEW TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION log_stmt()")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO egress_workload (job_id, principal, created_at) \
         SELECT gen_random_uuid(), $1, now() - interval '8 days' FROM generate_series(1, 1200)",
    )
    .bind(w.principal.0)
    .execute(&w.pool)
    .await
    .unwrap();
    let report = sweep(&w).await;
    assert_eq!(report.ended_expired, 1200);
    let mut sizes: Vec<i64> = sqlx::query_scalar("SELECT n FROM stmt_log")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    sizes.sort();
    assert_eq!(
        sizes,
        vec![200, 500, 500],
        "three statements, none over the bound"
    );
}

#[tokio::test]
async fn a_live_job_with_a_running_task_is_left_alone() {
    let w = world().await;
    let row = live_job(&w, "c1", "slow").await;
    age(&w, row.id.0, 900).await;
    w.fake
        .set_tool_jobs(listing(true, &[(row.id.0, ToolJobPhase::Active)]));
    assert_eq!(sweep(&w).await, SweepReport::default());
    assert!(is_live(&w.pool, row.id.0).await);
}

#[tokio::test]
async fn a_row_between_600_s_and_the_start_bound_plus_a_minute_is_kept() {
    let w = world().await;
    let slow = live_job(&w, "c1", "slow").await;
    age(&w, slow.id.0, 700).await;
    w.fake.set_tool_jobs(listing(true, &[]));
    let d = Arc::new(gated_with(&w, Uuid::new_v4(), LeaderGate::always(), 900));
    assert_eq!(
        job_registry_sweep::sweep_once(&d).await.unwrap(),
        SweepReport::default()
    );
    assert!(
        is_live(&w.pool, slow.id.0).await,
        "a start may take up to its bound"
    );
    age(&w, slow.id.0, 961).await;
    assert_eq!(
        job_registry_sweep::sweep_once(&d)
            .await
            .unwrap()
            .ended_orphan,
        1
    );
    assert_eq!(
        job_registry_sweep::orphan_age(0),
        job_registry_sweep::ORPHAN_AGE,
        "600 s is the floor"
    );
}

#[tokio::test]
async fn duplicate_job_ids_prefer_the_active_one() {
    let w = world().await;
    let row = live_job(&w, "c1", "slow").await;
    age(&w, row.id.0, 900).await;
    for order in [
        [ToolJobPhase::Finished, ToolJobPhase::Active],
        [ToolJobPhase::Active, ToolJobPhase::Deleting],
    ] {
        w.fake
            .set_tool_jobs(listing(true, &[(row.id.0, order[0]), (row.id.0, order[1])]));
        assert_eq!(sweep(&w).await, SweepReport::default(), "{order:?}");
    }
    assert!(is_live(&w.pool, row.id.0).await);
}
