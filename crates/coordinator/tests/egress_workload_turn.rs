//! Egress attribution of tool Jobs (docs/specs/2026-12-09-v2-egress-visibility.md V6): the turn fixes a Job id and commits the
//! `egress_workload` row before the Job is created, and a background task registers its task id (its broker token's workload).
mod common;

use common::*;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::JobResult;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::{run_turn, FakeCapability, FakeJobRunner};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

type Row = (
    Uuid,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<Uuid>,
    Option<Uuid>,
);

async fn row_of(pool: &sqlx::PgPool, job: Uuid) -> Option<Row> {
    sqlx::query_as("SELECT principal, turn_id, call_id, tool, task_id, agent_run_id FROM egress_workload WHERE job_id = $1")
        .bind(job)
        .fetch_optional(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_turn_registers_the_job_before_dispatch() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_tool(&pool, "fg").await;
    grant_both(&pool, &t.principal, "chan-1", "tool:fg").await;
    let canned = HashMap::from([(
        "fg".to_string(),
        JobResult::Ok(json!({"content": [{"type": "text", "text": "out"}], "isError": false})),
    )]);
    let fake = Arc::new(FakeJobRunner::new(canned));
    fake.probe_egress_workloads(pool.clone());
    let llm = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "call-7".into(),
                name: "fg".into(),
                arguments: json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        done(),
    ]));
    let mut d = rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    d.jobs = fake.clone();
    let ctx = turn_ctx(&pool, t.principal, "chan-1", "c1").await;
    let turn_id = ctx.turn_id.0.clone();
    tokio::time::timeout(
        Duration::from_secs(30),
        run_turn(&d, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("no hang")
    .expect("run_turn");

    let ids = fake.job_ids_for("fg");
    assert_eq!(ids.len(), 1);
    let (Some(job), registered) = ids[0] else {
        panic!("the call carried no Job id: {ids:?}")
    };
    assert_eq!(
        registered,
        Some(true),
        "the row was committed when the runner was entered"
    );
    assert_eq!(
        row_of(&pool, job).await,
        Some((
            t.principal.0,
            Some(turn_id),
            Some("call-7".into()),
            Some("fg".into()),
            None,
            None
        ))
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM egress_workload")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn a_background_task_registers_its_workload() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_background_tool(&pool, "slow", 3600, json!({})).await;
    grant_both(&pool, &t.principal, "chan-1", "tool:slow").await;
    let fake = Arc::new(FakeJobRunner::new(HashMap::new()));
    let llm = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "call-bg".into(),
                name: "slow".into(),
                arguments: json!({"x": 1}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        done(),
    ]));
    let mut d = rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    fake.probe_egress_workloads(pool.clone());
    d.jobs = fake.clone();
    d.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
        max_jobs: 32,
        max_deadline_seconds: 86_400,
        poll_interval: Duration::from_millis(10),
        ..BackgroundConfig::default()
    }));
    let ctx = turn_ctx(&pool, t.principal, "chan-1", "c1").await;
    let turn_id = ctx.turn_id.0.clone();
    tokio::time::timeout(
        Duration::from_secs(30),
        run_turn(&d, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("no hang")
    .expect("run_turn");

    let task: Uuid = sqlx::query_scalar("SELECT id FROM task WHERE source = 'job'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        row_of(&pool, task).await,
        Some((
            t.principal.0,
            Some(turn_id),
            None,
            Some("slow".into()),
            Some(task),
            None
        )),
        "the task id is the workload"
    );
}

/// Runs one foreground call of `fg` and returns the runner and the text the model read back for it.
async fn one_call(
    pool: &sqlx::PgPool,
    principal: kubeclaw_store::PrincipalId,
    call: &str,
) -> (Arc<FakeJobRunner>, String) {
    let canned = HashMap::from([(
        "fg".to_string(),
        JobResult::Ok(json!({"content": [{"type": "text", "text": "out"}], "isError": false})),
    )]);
    let fake = Arc::new(FakeJobRunner::new(canned));
    let llm = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: call.into(),
                name: "fg".into(),
                arguments: json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        done(),
    ]));
    let mut d = rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    d.jobs = fake.clone();
    let ctx = turn_ctx(pool, principal, "chan-1", "c1").await;
    tokio::time::timeout(
        Duration::from_secs(30),
        run_turn(&d, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("no hang")
    .expect("run_turn");
    let text = result_text(llm.requests().last().expect("a second request"), call);
    (fake, text)
}

/// A registration that fails refuses the call: the runner is never entered (so no Job and no token exist) and the model reads the fixed text.
#[tokio::test]
async fn registration_failure_fails_the_start_and_mints_nothing() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_tool(&pool, "fg").await;
    grant_both(&pool, &t.principal, "chan-1", "tool:fg").await;
    // Positive control: the same call runs while the registry works.
    let (fake, text) = one_call(&pool, t.principal, "call-ok").await;
    assert_eq!(fake.job_ids_for("fg").len(), 1);
    assert_eq!(text, "out");
    // The registry is unreachable: the store errors.
    sqlx::query("ALTER TABLE egress_workload RENAME TO egress_workload_gone")
        .execute(&pool)
        .await
        .unwrap();
    let (fake, text) = one_call(&pool, t.principal, "call-refused").await;
    assert!(
        fake.job_ids_for("fg").is_empty(),
        "the runner was entered: {:?}",
        fake.job_ids_for("fg")
    );
    assert_eq!(
        text,
        "tool fg could not be run: the job could not be registered"
    );
}

/// An erased user's call is refused the same way and writes no row.
#[tokio::test]
async fn an_erased_principal_starts_no_job() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_tool(&pool, "fg").await;
    grant_both(&pool, &t.principal, "chan-1", "tool:fg").await;
    sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE id = $1"#)
        .bind(t.principal.0)
        .execute(&pool)
        .await
        .unwrap();
    let (fake, text) = one_call(&pool, t.principal, "call-refused").await;
    assert!(fake.job_ids_for("fg").is_empty());
    assert_eq!(
        text,
        "tool fg could not be run: the job could not be registered"
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM egress_workload")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

/// A background start whose registration fails ends the task row failed and starts no Job.
#[tokio::test]
async fn a_refused_background_registration_ends_the_task_failed_and_starts_nothing() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_background_tool(&pool, "slow", 3600, json!({})).await;
    grant_both(&pool, &t.principal, "chan-1", "tool:slow").await;
    // The registration insert fails; the table stays, because the end paths update it in the same transaction as the task row.
    sqlx::query("CREATE FUNCTION refuse_registration() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'registration refused'; END $$")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER refuse_registration BEFORE INSERT ON egress_workload FOR EACH ROW EXECUTE FUNCTION refuse_registration()")
        .execute(&pool)
        .await
        .unwrap();
    let fake = Arc::new(FakeJobRunner::new(HashMap::new()));
    let llm = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "call-bg".into(),
                name: "slow".into(),
                arguments: json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        done(),
    ]));
    let mut d = rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    d.jobs = fake.clone();
    d.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
        max_jobs: 32,
        max_deadline_seconds: 86_400,
        poll_interval: Duration::from_millis(10),
        ..BackgroundConfig::default()
    }));
    let ctx = turn_ctx(&pool, t.principal, "chan-1", "c1").await;
    tokio::time::timeout(
        Duration::from_secs(30),
        run_turn(&d, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("no hang")
    .expect("run_turn");
    assert_eq!(
        result_text(llm.requests().last().unwrap(), "call-bg"),
        "background tool could not be started"
    );
    let status: String = sqlx::query_scalar("SELECT status::text FROM task WHERE source = 'job'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "failed");
    assert!(fake.job_ids_for("slow").is_empty(), "no Job was started");
}
