//! G5c delivery, framing and audit for JOB rows (docs/specs/2026-10-07-v2-background-tool-jobs.md §14): a completed
//! background tool becomes ONE follow-up framed `from tool <name>`, authorized on `tool:<name>` (not
//! `capability:<name>`), audited with `via = tool:<name>`; job rows never get a capability notification.
mod common;

use common::*;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::delivery::{tool_use_id, DeliveryOutcome};
use kubeclaw_coordinator::task::{task_header, task_tick_and_wait, JOB_TIMEOUT_RESULT_TEXT};
use kubeclaw_coordinator::{FakeCapability, TurnDeps};
use kubeclaw_store::task::{self, DeliveryStatus, TaskRow, TaskStatus};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const HANG: Duration = Duration::from_secs(30);

struct S {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    deps: Arc<TurnDeps>,
    cap: Arc<FakeCapability>,
    llm: Arc<FakeLlm>,
}

/// alice on `chan-1` (granted `capability:echo`, plus `tool:slow` when `grant_tool`), the capability `echo`
/// (tasks) with `svc:echo`, a background tool `slow`, conversation `c1`, an LLM scripted with `n` text replies.
async fn world(n: usize, grant_tool: bool) -> S {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_background_tool(&pool, "slow", 3600, json!({})).await;
    if grant_tool {
        grant_both(&pool, &t.principal, "chan-1", "tool:slow").await;
    }
    let replies: Vec<Vec<StreamEvent>> = (0..n)
        .map(|i| {
            vec![
                StreamEvent::TextDelta(format!("reply {i}")),
                StreamEvent::End {
                    stop_reason: "end_turn".into(),
                },
            ]
        })
        .collect();
    let llm = Arc::new(FakeLlm::scripted(replies));
    let cap = Arc::new(FakeCapability::new(vec![], HashMap::new()));
    let deps = Arc::new(rich_deps(
        pool.clone(),
        llm.clone(),
        cap.clone(),
        Arc::new(RecordingSink::default()),
    ));
    S {
        pool,
        _g: g,
        principal: t.principal,
        deps,
        cap,
        llm,
    }
}

async fn tick(s: &S) -> Vec<(task::TaskId, DeliveryOutcome)> {
    tokio::time::timeout(HANG, task_tick_and_wait(&s.deps))
        .await
        .expect("a tick must not hang")
}

async fn fresh(s: &S, id: task::TaskId) -> TaskRow {
    task::get_task(&s.pool, id).await.unwrap().unwrap()
}

#[tokio::test]
async fn a_completed_job_is_delivered_as_one_follow_up_framed_from_the_tool() {
    let s = world(1, true).await;
    let row = completed_job(
        &s.pool,
        s.principal,
        "c1",
        "slow",
        json!([{"type": "text", "text": "found 3 issues"}]),
        false,
    )
    .await;
    assert_eq!(tick(&s).await, vec![(row.id, DeliveryOutcome::Started)]);
    assert_eq!(fresh(&s, row.id).await.delivery, DeliveryStatus::Delivered);
    let seen = result_text(&s.llm.requests()[0], &tool_use_id(row.id));
    assert_eq!(
        seen,
        format!(
            "{}\nfound 3 issues",
            task_header(&row.id.0.to_string(), "job", "slow", "completed")
        )
    );
    assert!(seen.starts_with(&format!(
        "[background task {} from tool slow finished: completed;",
        row.id.0
    )));
    // ONE follow-up: a second tick delivers nothing.
    assert!(tick(&s).await.is_empty());
    assert_eq!(s.llm.requests().len(), 1);
}

#[tokio::test]
async fn an_overdue_job_times_out_with_the_job_text_and_the_capability_is_never_notified() {
    let s = world(1, true).await;
    let late = create_job_row(&s.pool, s.principal, "chan-1", "c1", "slow", None).await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(late.id.0)
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(tick(&s).await, vec![(late.id, DeliveryOutcome::Started)]);
    assert_eq!(fresh(&s, late.id).await.status, TaskStatus::TimedOut);
    let seen = result_text(&s.llm.requests()[0], &tool_use_id(late.id));
    assert!(
        seen.contains("from tool slow finished: timed_out;")
            && seen.ends_with(JOB_TIMEOUT_RESULT_TEXT),
        "{seen}"
    );
    // A job row never gets a capability notification (the Job is deleted instead). Positive control: the same-age
    // cancelled CAPABILITY row of a same-named capability does get one.
    assert!(
        s.cap.task_notices().is_empty(),
        "no notification for a job row"
    );
    let cap_row = running_task(&s.pool, s.principal, "c1", "cap-late").await;
    task::admin_cancel_task(&s.pool, cap_row.id, s.principal)
        .await
        .unwrap();
    tick(&s).await;
    assert_eq!(
        s.cap.task_notices().len(),
        1,
        "positive control: a capability row is notified"
    );
}

#[tokio::test]
async fn delivery_authorizes_the_tool_for_a_job_row_and_the_capability_for_a_capability_row() {
    // alice holds NO tool:slow grant: the job result is refused (audited, silent), and the audit says tool:slow.
    let s = world(1, false).await;
    let row = completed_job(
        &s.pool,
        s.principal,
        "c1",
        "slow",
        json!([{"type": "text", "text": "x"}]),
        false,
    )
    .await;
    assert_eq!(
        tick(&s).await,
        vec![(row.id, DeliveryOutcome::Refused("authorization"))]
    );
    assert_eq!(fresh(&s, row.id).await.delivery, DeliveryStatus::Refused);
    let denied_tool: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = 'tool:slow' AND verdict = 'deny'",
    )
    .fetch_one(&s.pool)
    .await
    .unwrap();
    assert!(
        denied_tool >= 1,
        "the policy engine denied tool:slow, not capability:slow"
    );
    let via: Option<String> = sqlx::query_scalar("SELECT via FROM authz_audit WHERE resource = $1 AND reason = 'task result refused: authorization'")
        .bind(format!("task:{}", row.id.0)).fetch_one(&s.pool).await.unwrap();
    assert_eq!(via.as_deref(), Some("tool:slow"));
    assert!(
        s.llm.requests().is_empty(),
        "a refused delivery runs no turn"
    );

    // Positive control: granting tool:slow delivers the same shape of row.
    grant_both(&s.pool, &s.principal, "chan-1", "tool:slow").await;
    let ok = completed_job(
        &s.pool,
        s.principal,
        "c1",
        "slow",
        json!([{"type": "text", "text": "y"}]),
        false,
    )
    .await;
    let outcomes = tick(&s).await;
    assert_eq!(
        outcomes,
        vec![(ok.id, DeliveryOutcome::Started)],
        "granted: delivered, not merely 'not refused'"
    );
    let reqs = s.llm.requests();
    assert_eq!(reqs.len(), 1, "exactly one follow-up turn ran");
    assert!(
        result_text(&reqs[0], &tool_use_id(ok.id)).contains("from tool slow finished: completed;"),
        "the follow-up carries the framed job result"
    );

    // The capability twin: no capability:echo grant -> refused on capability:echo.
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, "chan-1").await;
    seed_capability_with_uses(
        &pool,
        "echo",
        "http://echo.test/mcp",
        json!({"tasks": true}),
    )
    .await;
    seed_service_principal(&pool, "echo").await;
    let deps = Arc::new(rich_deps(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![])),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    ));
    let twin = completed_task(
        &pool,
        alice,
        "c1",
        "t-1",
        json!([{"type": "text", "text": "x"}]),
        false,
    )
    .await;
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&deps))
        .await
        .unwrap();
    assert_eq!(
        out,
        vec![(twin.id, DeliveryOutcome::Refused("authorization"))]
    );
    let denied_cap: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = 'capability:echo' AND verdict = 'deny'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(denied_cap >= 1);
    let via: Option<String> = sqlx::query_scalar("SELECT via FROM authz_audit WHERE resource = $1 AND reason = 'task result refused: authorization'")
        .bind(format!("task:{}", twin.id.0)).fetch_one(&pool).await.unwrap();
    assert_eq!(
        via.as_deref(),
        Some("capability:echo"),
        "capability rows keep their label"
    );
}

#[tokio::test]
async fn a_reserved_prefix_external_id_from_a_capability_creates_no_task_and_logs_one_warning() {
    // Through the real parser and the real attach path: `JOB:x` is a malformed _meta (one warn naming the rule),
    // `jobs:x` is a task.
    use kubeclaw_coordinator::{run_turn, CallResult};
    let log = shared_log_buf();
    let mut warned = 0;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    for (ext, expect_task) in [
        ("JOB:x", false),
        ("job:0b0f6a52-1111-4222-8333-444455556666", false),
        ("jobs:x", true),
    ] {
        let mut results = HashMap::new();
        results.insert(
            "slow_task".to_string(),
            CallResult {
                content: json!([{"type": "text", "text": "started"}]),
                is_error: false,
                structured_content: None,
            },
        );
        let cap = Arc::new(
            FakeCapability::new(vec![tool("slow_task")], results)
                .with_meta("slow_task", slow_task_meta(ext, 3600, "scan")),
        );
        let id = format!("call-{}", uuid::Uuid::new_v4().simple());
        let llm = Arc::new(FakeLlm::scripted(vec![
            tool_call(&id, "echo__slow_task", json!({})),
            done(),
        ]));
        let deps = rich_deps(
            pool.clone(),
            llm.clone(),
            cap,
            Arc::new(RecordingSink::default()),
        );
        let ctx = turn_ctx(&pool, t.principal, "chan-1", &format!("c-{}", ext.len())).await;
        tokio::time::timeout(HANG, run_turn(&deps, ctx, Some("go".into()), Vec::new()))
            .await
            .unwrap()
            .unwrap();
        let seen = result_text(&llm.requests()[1], &id);
        assert_eq!(seen.contains("started:"), expect_task, "{ext}: {seen}");
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE external_key = lower($1)")
            .bind(ext)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, i64::from(expect_task), "{ext}");
        // The warning is the only observable that survives mutation 1 (the table CHECK also refuses the row): exactly one
        // warn per reserved id so far, none for the `jobs:x` control.
        warned += i32::from(!expect_task);
        let text = String::from_utf8(log.lock().unwrap().clone()).unwrap();
        assert_eq!(
            text.matches("external_id (the job: prefix is reserved)")
                .count() as i32,
            warned,
            "{ext}"
        );
    }
}

/// Delivery authorizes UNDER the channel ceiling: a user who holds `tool:slow` on a channel that does not is refused.
#[tokio::test]
async fn a_job_result_is_withheld_when_only_the_user_holds_the_tool_grant_not_the_channel() {
    let s = world(1, false).await;
    grant_role(
        &s.pool,
        "user",
        &s.principal.0.to_string(),
        "invoke",
        "tool:slow",
    )
    .await;
    let row = completed_job(
        &s.pool,
        s.principal,
        "c1",
        "slow",
        json!([{"type": "text", "text": "x"}]),
        false,
    )
    .await;
    assert_eq!(
        tick(&s).await,
        vec![(row.id, DeliveryOutcome::Refused("authorization"))]
    );
    assert!(
        s.llm.requests().is_empty(),
        "no turn for a refused delivery"
    );
    // Positive control: the channel grant delivers an identical row.
    grant_role(&s.pool, "channel_instance", "chan-1", "invoke", "tool:slow").await;
    let ok = completed_job(
        &s.pool,
        s.principal,
        "c1",
        "slow",
        json!([{"type": "text", "text": "y"}]),
        false,
    )
    .await;
    assert_eq!(tick(&s).await, vec![(ok.id, DeliveryOutcome::Started)]);
}
