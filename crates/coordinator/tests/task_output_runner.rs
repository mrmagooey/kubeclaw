//! Result precedence and the sweeper step (docs/specs/2026-10-30-v2-task-progress-and-output.md 4.6) over a real Postgres:
//! `finish_with` replaces the Job's result only for `Error { exit_code: 0 }` on a row with a finished output.
mod common;

use common::*;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::JobResult;
use kubeclaw_coordinator::task::background::{self, output_replacement, BackgroundJobs};
use kubeclaw_coordinator::task::background_text::OUTPUT_RESULT_TEXT;
use kubeclaw_coordinator::task::sweep;
use kubeclaw_coordinator::{FakeCapability, TurnDeps};
use kubeclaw_store::task::{self, TaskRow, TaskStatus};
use kubeclaw_store::task_output::{self as out, FinishOutcome};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    deps: Arc<TurnDeps>,
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_background_tool(&pool, "slow", 3600, json!({})).await;
    grant_both(&pool, &t.principal, "chan-1", "tool:slow").await;
    let mut deps = rich_deps(
        pool.clone(),
        Arc::new(kubeclaw_coordinator::llm::FakeLlm::scripted(vec![])),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    deps.background = Arc::new(BackgroundJobs::new(BackgroundConfig::default()));
    W { pool, _g: g, principal: t.principal, deps: Arc::new(deps) }
}

async fn job(w: &W) -> TaskRow {
    create_job_row(&w.pool, w.principal, "chan-1", "c1", "slow", None).await
}

async fn with_output(w: &W, bytes: &[u8]) -> TaskRow {
    let row = job(w).await;
    out::stage_chunk(&w.pool, row.id, 0, bytes, 1 << 20).await.unwrap();
    assert!(matches!(out::finish_output(&w.pool, row.id).await.unwrap(), FinishOutcome::Finished { .. }));
    row
}

fn too_large(exit: i32) -> JobResult {
    JobResult::Error { exit_code: exit, stderr_tail: "tool output too large".into() }
}

#[test]
fn output_replacement_exists_only_for_an_error_with_exit_code_zero() {
    assert_eq!(output_replacement(&too_large(0)), Some(json!([{"type": "text", "text": OUTPUT_RESULT_TEXT}])));
    assert_eq!(output_replacement(&JobResult::Error { exit_code: 0, stderr_tail: "not json".into() }).is_some(), true, "not one JSON value");
    for no in [
        too_large(1),
        too_large(3),
        too_large(137),
        JobResult::Ok(json!({"content": [], "isError": false})),
        JobResult::Timeout,
    ] {
        assert_eq!(output_replacement(&no), None, "{no:?}");
    }
}

#[tokio::test]
async fn finish_with_prefers_the_output_only_for_exit_zero_errors() {
    let w = world().await;
    // exit 0 + over-cap log + output: completed, the replacement text, not an error
    let a = with_output(&w, b"report").await;
    assert!(background::finish_with(&w.pool, &a, too_large(0), &[]).await);
    let a = task::get_task(&w.pool, a.id).await.unwrap().unwrap();
    assert_eq!((a.status, a.result_is_error), (TaskStatus::Completed, Some(false)));
    assert_eq!(a.result_preview.as_deref(), Some(OUTPUT_RESULT_TEXT));
    // exit 0 + valid JSON + output: the JSON is KEPT (the output is attached at delivery regardless)
    let b = with_output(&w, b"report").await;
    let ok = JobResult::Ok(json!({"content": [{"type": "text", "text": "the JSON result"}], "isError": false}));
    assert!(background::finish_with(&w.pool, &b, ok, &[]).await);
    assert_eq!(task::get_task(&w.pool, b.id).await.unwrap().unwrap().result_preview.as_deref(), Some("the JSON result"));
    // exit 3 + output: failed, the stderr tail, output kept for the failed-run label
    let c = with_output(&w, b"report").await;
    assert!(background::finish_with(&w.pool, &c, too_large(3), &[]).await);
    let c2 = task::get_task(&w.pool, c.id).await.unwrap().unwrap();
    assert_eq!((c2.status, c2.result_is_error), (TaskStatus::Failed, Some(true)));
    assert!(out::load_output(&w.pool, c.id).await.unwrap().is_some());
    // exit 0 + over-cap log + NO output: the old behaviour (failed, tool exited 0: ...)
    let d = job(&w).await;
    assert!(background::finish_with(&w.pool, &d, too_large(0), &[]).await);
    let d = task::get_task(&w.pool, d.id).await.unwrap().unwrap();
    assert_eq!((d.status, d.result_preview.as_deref()), (TaskStatus::Failed, Some("tool exited 0: tool output too large")));
    // a failed-start result (exit 1, as Decision::Fail and a start_background Err build) never prefers the output
    let e = with_output(&w, b"report").await;
    assert!(background::finish_with(&w.pool, &e, JobResult::Error { exit_code: 1, stderr_tail: "the tool could not be run".into() }, &[]).await);
    assert_eq!(task::get_task(&w.pool, e.id).await.unwrap().unwrap().status, TaskStatus::Failed);
    // the sweeper's timeout path (JobResult::Timeout through finish_with) keeps the output and does not replace anything
    let f = with_output(&w, b"report").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1").bind(f.id.0).execute(&w.pool).await.unwrap();
    assert!(!background::finish_with(&w.pool, &f, JobResult::Timeout, &[]).await, "timed out: the result is discarded");
    assert!(out::load_output(&w.pool, f.id).await.unwrap().is_some());
}

#[tokio::test]
async fn the_sweep_has_a_step_for_staged_output_and_reports_it() {
    let w = world().await;
    let staging = job(&w).await;
    out::stage_chunk(&w.pool, staging.id, 0, b"partial", 1 << 20).await.unwrap();
    out::stage_chunk(&w.pool, staging.id, 7, b" and more", 1 << 20).await.unwrap(); // two chunk rows: the report counts chunk rows (P19)
    let live = job(&w).await;
    out::stage_chunk(&w.pool, live.id, 0, b"live", 1 << 20).await.unwrap();
    task::admin_cancel_task(&w.pool, staging.id, w.principal).await.unwrap();
    let report = sweep::sweep(&w.deps).await.unwrap();
    assert_eq!((report.output_chunks_dropped, report.outputs_cleared), (2, 0));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM task_output_chunk WHERE task_id = $1").bind(live.id.0).fetch_one(&w.pool).await.unwrap(),
        1,
        "the running task's chunks are untouched (positive control)"
    );
    assert_eq!(sweep::sweep(&w.deps).await.unwrap(), sweep::SweepReport::default(), "idempotent: the next tick reports nothing");
}
