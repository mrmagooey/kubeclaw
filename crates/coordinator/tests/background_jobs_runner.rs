//! G5c supervisor, reconciler and reaper (docs/specs/2026-10-07-v2-background-tool-jobs.md §8-§10) over a real
//! Postgres and the scripted FakeJobRunner. Nothing sleeps: supervisors run at a 10 ms poll and tests wait for the
//! in-flight set to drain (`wait_idle`) under a hang guard; time-dependent rows are set by UPDATE.
mod common;

use common::*;
use kubeclaw_coordinator::config::{BackgroundConfig, RunnerBounds};
use kubeclaw_coordinator::jobs::fake::{FakeDelete, FakeStart};
use kubeclaw_coordinator::jobs::{
    BackgroundStart, BgObservation, JobResult, ToolInvocation, ToolManifestRow,
};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::background::{self, BackgroundJobs, Mode};
use kubeclaw_coordinator::task::delivery::{tool_use_id, DeliveryOutcome};
use kubeclaw_coordinator::task::{task_header, task_tick_and_wait};
use kubeclaw_coordinator::{FakeCapability, FakeJobRunner, TurnDeps};
use kubeclaw_store::task::{self, TaskId, TaskRow, TaskStatus};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const HANG: Duration = Duration::from_secs(30);

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    fake: Arc<FakeJobRunner>,
    llm: Arc<FakeLlm>,
    deps: Arc<TurnDeps>,
}

async fn world_with(start_seconds: u64, replies: usize) -> W {
    world_bounded(start_seconds, replies, RunnerBounds::default()).await
}

async fn world_bounded(start_seconds: u64, replies: usize, bounds: RunnerBounds) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_background_tool(&pool, "slow", 3600, json!({})).await;
    grant_both(&pool, &t.principal, "chan-1", "tool:slow").await;
    let fake = Arc::new(FakeJobRunner::new(HashMap::new()));
    let script: Vec<Vec<StreamEvent>> = (0..replies)
        .map(|i| {
            vec![
                StreamEvent::TextDelta(format!("reply {i}")),
                StreamEvent::End {
                    stop_reason: "end_turn".into(),
                },
            ]
        })
        .collect();
    let llm = Arc::new(FakeLlm::scripted(script));
    let mut deps = rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    deps.jobs = fake.clone();
    deps.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
        start_seconds,
        poll_interval: Duration::from_millis(10),
        bounds,
        ..BackgroundConfig::default()
    }));
    W {
        pool,
        _g: g,
        principal: t.principal,
        fake,
        llm,
        deps: Arc::new(deps),
    }
}

async fn world() -> W {
    world_with(300, 2).await
}

async fn job(w: &W, conv_ref: &str) -> TaskRow {
    create_job_row(&w.pool, w.principal, "chan-1", conv_ref, "slow", None).await
}

async fn fresh(w: &W, id: TaskId) -> TaskRow {
    task::get_task(&w.pool, id).await.unwrap().unwrap()
}

async fn age(w: &W, id: TaskId, secs: i64) {
    sqlx::query("UPDATE task SET created_at = now() - make_interval(secs => $2) WHERE id = $1")
        .bind(id.0)
        .bind(secs as f64)
        .execute(&w.pool)
        .await
        .unwrap();
}

async fn idle(w: &W) {
    tokio::time::timeout(HANG, w.deps.background.wait_idle())
        .await
        .expect("supervisors drain");
}

fn adopt(w: &W, row: TaskRow) {
    let guard = w.deps.background.register(row.id).expect("not in flight");
    background::spawn_supervisor(
        w.pool.clone(),
        w.deps.jobs.clone(),
        w.deps.background.clone(),
        guard,
        row,
        Mode::Adopt,
    );
}

fn ok_result(text: &str) -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": text}], "isError": false}))
}

fn finished() -> BgObservation {
    BgObservation::Finished {
        exit_code: 0,
        reason: Some("Completed".into()),
        fed: true,
    }
}

fn tool_row() -> ToolManifestRow {
    ToolManifestRow {
        sandbox: None,
        volumes: Vec::new(),
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
        uses: Default::default(),
        name: "slow".into(),
        image: "registry.example/slow@sha256:0".into(),
        description: "d".into(),
        args_json_schema: json!({}),
        credentials: vec![],
        resources: json!({}),
        timeout_seconds: 30,
        needs_workspace: false,
        identity_claims: None,
        background_deadline_seconds: Some(3600),
        background_reporting: false,
        scratch_mib: None,
        run_as: None,
        shm_mib: None,
        exec: None,
        network: None,
    }
}

fn fresh_mode(row: &TaskRow) -> Mode {
    Mode::Fresh(Box::new(BackgroundStart {
        services: Default::default(),
        task: row.id,
        tool: tool_row(),
        inv: ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: "slow".into(),
            arguments: json!({}),
            turn_id: "t".into(),
            workspace: "/workspace/t".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        },
        principal: row.principal,
        attachments: vec![],
        delegation: None,
        identity: None,
        deadline_seconds: 3600,
        created_at: row.created_at,
    }))
}

async fn reaped(w: &W, id: TaskId) -> bool {
    sqlx::query_scalar("SELECT job_reaped_at IS NOT NULL FROM task WHERE id = $1")
        .bind(id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

fn count(ids: &[TaskId], id: TaskId) -> usize {
    ids.iter().filter(|i| **i == id).count()
}

#[tokio::test]
async fn a_supervised_job_completes_the_row_and_the_next_tick_reaps_it_and_delivers_one_follow_up()
{
    let w = world().await;
    let row = job(&w, "c1").await;
    w.fake.script_observations(
        row.id,
        vec![Ok(BgObservation::Running { fed: true }), Ok(finished())],
    );
    w.fake
        .script_collect(row.id, vec![Ok(ok_result("3 issues"))]);
    adopt(&w, row.clone());
    idle(&w).await;
    let done = fresh(&w, row.id).await;
    assert_eq!(done.status, TaskStatus::Completed);
    assert_eq!(w.fake.collected(), vec![row.id]);
    assert!(
        w.fake.deleted().is_empty(),
        "the supervisor NEVER deletes (the reaper is the only deleter)"
    );
    let users_before: i64 = sqlx::query_scalar("SELECT count(*) FROM message WHERE role = 'user'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    // ONE tick: sweep -> reconcile -> reap -> deliver.
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&w.deps))
        .await
        .unwrap();
    assert_eq!(out, vec![(row.id, DeliveryOutcome::Started)]);
    assert_eq!(
        count(&w.fake.deleted(), row.id),
        1,
        "the reaper deleted the Job exactly once"
    );
    assert!(reaped(&w, row.id).await);
    let seen = result_text(&w.llm.requests()[0], &tool_use_id(row.id));
    assert!(
        seen.starts_with(&task_header(
            &row.id.0.to_string(),
            "job",
            "slow",
            "completed"
        )),
        "{seen}"
    );
    assert!(seen.contains("3 issues"));
    let users_after: i64 = sqlx::query_scalar("SELECT count(*) FROM message WHERE role = 'user'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(users_after, users_before, "no user message is added");
    // A second tick neither re-delivers nor re-deletes.
    tokio::time::timeout(HANG, task_tick_and_wait(&w.deps))
        .await
        .unwrap();
    assert_eq!(count(&w.fake.deleted(), row.id), 1);
    assert_eq!(w.llm.requests().len(), 1);
}

#[tokio::test]
async fn every_failure_shape_completes_the_row_failed_with_the_foreground_texts() {
    // (observation sequence, collect, expected status, expected preview prefix)
    #[allow(clippy::type_complexity)]
    let cases: Vec<(
        &str,
        Vec<Result<BgObservation, String>>,
        Option<JobResult>,
        TaskStatus,
        &str,
    )> = vec![
        (
            "exit 2",
            vec![Ok(finished())],
            Some(JobResult::Error {
                exit_code: 2,
                stderr_tail: "boom".into(),
            }),
            TaskStatus::Failed,
            "tool exited 2: boom",
        ),
        (
            "non-JSON log",
            vec![Ok(finished())],
            Some(JobResult::Error {
                exit_code: 0,
                stderr_tail: "not json".into(),
            }),
            TaskStatus::Failed,
            "tool exited 0: not json",
        ),
        (
            "too large",
            vec![Ok(finished())],
            Some(JobResult::Error {
                exit_code: 1,
                stderr_tail: "tool output too large".into(),
            }),
            TaskStatus::Failed,
            "tool exited 1: tool output too large",
        ),
        (
            "deadline",
            vec![Ok(BgObservation::DeadlineExceeded)],
            None,
            TaskStatus::Failed,
            "tool timed out",
        ),
        (
            "missing",
            vec![Ok(BgObservation::Missing)],
            None,
            TaskStatus::Failed,
            "tool exited 1: the tool could not be run",
        ),
        (
            "pod lost",
            vec![Ok(BgObservation::PodLost)],
            None,
            TaskStatus::Failed,
            "tool exited 1: the tool's pod was lost",
        ),
        (
            "terminating",
            vec![Ok(BgObservation::Terminating)],
            None,
            TaskStatus::Failed,
            "tool exited 1: the tool's pod was lost",
        ),
        (
            "ok",
            vec![Ok(finished())],
            Some(ok_result("fine")),
            TaskStatus::Completed,
            "fine",
        ),
    ];
    for (name, obs, collect, status, preview) in cases {
        let w = world().await;
        let row = job(&w, "c1").await;
        w.fake.script_observations(row.id, obs);
        if let Some(c) = collect {
            w.fake.script_collect(row.id, vec![Ok(c)]);
        }
        adopt(&w, row.clone());
        idle(&w).await;
        let done = fresh(&w, row.id).await;
        assert_eq!(done.status, status, "{name}");
        assert!(
            done.result_preview.as_deref().unwrap().starts_with(preview),
            "{name}: {:?}",
            done.result_preview
        );
    }
}

#[tokio::test]
async fn an_observation_error_and_a_collect_error_are_retried_not_decided() {
    let w = world().await;
    let row = job(&w, "c1").await;
    // Two failed measurements, then the real state: the row must still end completed.
    w.fake.script_observations(
        row.id,
        vec![Err("api 500".into()), Err("api 503".into()), Ok(finished())],
    );
    w.fake
        .script_collect(row.id, vec![Err("log 500".into()), Ok(ok_result("fine"))]);
    adopt(&w, row.clone());
    idle(&w).await;
    assert_eq!(fresh(&w, row.id).await.status, TaskStatus::Completed);
    assert_eq!(
        w.fake.collected().len(),
        2,
        "the failed collect was retried on the next poll"
    );
    assert!(w.fake.observed(row.id) >= 3);
}

#[tokio::test]
async fn a_terminal_row_stops_the_supervisor_without_a_single_observation_and_only_the_reaper_deletes(
) {
    let w = world().await;
    let row = job(&w, "c1").await;
    task::admin_cancel_task(&w.pool, row.id, w.principal)
        .await
        .unwrap();
    adopt(&w, row.clone());
    idle(&w).await;
    assert_eq!(
        w.fake.observed(row.id),
        0,
        "the first poll reads the terminal row and returns"
    );
    assert_eq!(fresh(&w, row.id).await.status, TaskStatus::Cancelled);
    assert!(w.fake.collected().is_empty() && w.fake.deleted().is_empty());
    let r = background::reap(&w.deps).await.unwrap();
    assert_eq!((r.reaped, r.failed), (1, 0));
    assert_eq!(count(&w.fake.deleted(), row.id), 1);
    assert!(reaped(&w, row.id).await);
    // Cancelled while running: the supervisor stops on its next poll WITHOUT completing or collecting.
    let live = job(&w, "c2").await;
    w.fake
        .script_observations(live.id, vec![Ok(BgObservation::Running { fed: true })]);
    adopt(&w, live.clone());
    task::admin_cancel_task(&w.pool, live.id, w.principal)
        .await
        .unwrap();
    idle(&w).await;
    assert_eq!(fresh(&w, live.id).await.status, TaskStatus::Cancelled);
    assert!(!w.fake.collected().contains(&live.id));
}

#[tokio::test]
async fn a_start_failure_fails_the_row_and_only_the_reaper_deletes_the_job() {
    // Round-3 (a), mutation 10: the supervisor never deletes on a start-bound failure.
    for (name, script) in [
        (
            "failed result",
            FakeStart::Failed(JobResult::Error {
                exit_code: 1,
                stderr_tail: "the tool could not be run".into(),
            }),
        ),
        ("infra error", FakeStart::Error("boom".into())),
    ] {
        let w = world().await;
        let row = job(&w, "c1").await;
        w.fake.script_start(row.id, script);
        let guard = w.deps.background.register(row.id).unwrap();
        background::spawn_supervisor(
            w.pool.clone(),
            w.deps.jobs.clone(),
            w.deps.background.clone(),
            guard,
            row.clone(),
            fresh_mode(&row),
        );
        idle(&w).await;
        let done = fresh(&w, row.id).await;
        assert_eq!(done.status, TaskStatus::Failed, "{name}");
        assert!(
            done.result_preview
                .as_deref()
                .unwrap()
                .contains("the tool could not be run"),
            "{name}"
        );
        assert_eq!(w.fake.started().len(), 1);
        assert!(
            w.fake.deleted().is_empty(),
            "{name}: the supervisor must not delete"
        );
        background::reap(&w.deps).await.unwrap();
        assert_eq!(
            count(&w.fake.deleted(), row.id),
            1,
            "{name}: then exactly one delete by the reaper"
        );
    }
}

#[tokio::test]
async fn the_start_bound_is_counted_from_the_row_and_a_hung_start_fails_the_task() {
    // A row already older than the bound fails WITHOUT calling the runner.
    let w = world_with(10, 0).await;
    let old = job(&w, "c1").await;
    age(&w, old.id, 60).await;
    let old = fresh(&w, old.id).await;
    let guard = w.deps.background.register(old.id).unwrap();
    background::spawn_supervisor(
        w.pool.clone(),
        w.deps.jobs.clone(),
        w.deps.background.clone(),
        guard,
        old.clone(),
        fresh_mode(&old),
    );
    idle(&w).await;
    assert_eq!(fresh(&w, old.id).await.status, TaskStatus::Failed);
    assert!(
        w.fake.started().is_empty(),
        "no start was attempted for an already-expired row"
    );
    // A start that never returns is cut at the bound (10 s minimum in production; 1 s here).
    let w = world_with(1, 0).await;
    let row = job(&w, "c1").await;
    w.fake.script_start(row.id, FakeStart::Hang);
    let guard = w.deps.background.register(row.id).unwrap();
    background::spawn_supervisor(
        w.pool.clone(),
        w.deps.jobs.clone(),
        w.deps.background.clone(),
        guard,
        row.clone(),
        fresh_mode(&row),
    );
    idle(&w).await;
    assert_eq!(fresh(&w, row.id).await.status, TaskStatus::Failed);
    assert_eq!(
        w.fake.started().len(),
        1,
        "positive control: a young row DID start"
    );
}

/// Spec §9.2 as a table: one case per reconciler decision. `age_secs` is applied to `created_at`; the start bound is 300.
#[tokio::test]
async fn the_reconciler_applies_every_row_of_the_decision_table_after_a_restart() {
    use BgObservation::*;
    struct Case {
        name: &'static str,
        obs: Result<BgObservation, String>,
        age_secs: i64,
        collect: Option<JobResult>,
        expect: Option<(TaskStatus, &'static str)>, // None = untouched and still running
    }
    let cases = vec![
        Case {
            name: "1 missing",
            obs: Ok(Missing),
            age_secs: 10,
            collect: None,
            expect: Some((TaskStatus::Failed, "the tool could not be run")),
        },
        Case {
            name: "2 terminating",
            obs: Ok(Terminating),
            age_secs: 10,
            collect: None,
            expect: Some((TaskStatus::Failed, "the tool's pod was lost")),
        },
        Case {
            name: "3 deadline",
            obs: Ok(DeadlineExceeded),
            age_secs: 10,
            collect: None,
            expect: Some((TaskStatus::Failed, "tool timed out")),
        },
        Case {
            name: "4 finished fed",
            obs: Ok(finished()),
            age_secs: 10,
            collect: Some(ok_result("done")),
            expect: Some((TaskStatus::Completed, "done")),
        },
        Case {
            name: "5 pod lost",
            obs: Ok(PodLost),
            age_secs: 10,
            collect: None,
            expect: Some((TaskStatus::Failed, "the tool's pod was lost")),
        },
        Case {
            name: "7 finished NOT fed",
            obs: Ok(Finished {
                exit_code: 0,
                reason: None,
                fed: false,
            }),
            age_secs: 10,
            collect: Some(ok_result("forged")),
            expect: Some((TaskStatus::Failed, "the tool could not be run")),
        },
        Case {
            name: "10/11 pending young",
            obs: Ok(Pending { fed: false }),
            age_secs: 10,
            collect: None,
            expect: None,
        },
        Case {
            name: "10/11 pending just under the bound",
            obs: Ok(Pending { fed: false }),
            age_secs: 290,
            collect: None,
            expect: None,
        },
        Case {
            name: "10/11 pending old",
            obs: Ok(Pending { fed: false }),
            age_secs: 400,
            collect: None,
            expect: Some((TaskStatus::Failed, "the tool could not be run")),
        },
        Case {
            name: "12 pending fed",
            obs: Ok(Pending { fed: true }),
            age_secs: 10,
            collect: None,
            expect: Some((TaskStatus::Failed, "the tool's pod was lost")),
        },
        Case {
            name: "14 running not fed young",
            obs: Ok(Running { fed: false }),
            age_secs: 10,
            collect: None,
            expect: None,
        },
        Case {
            name: "14 running not fed old",
            obs: Ok(Running { fed: false }),
            age_secs: 400,
            collect: None,
            expect: Some((TaskStatus::Failed, "the tool could not be run")),
        },
        Case {
            name: "13 running fed (adopt)",
            obs: Ok(Running { fed: true }),
            age_secs: 4000,
            collect: None,
            expect: None,
        },
        Case {
            name: "16 api error",
            obs: Err("api 500".into()),
            age_secs: 4000,
            collect: None,
            expect: None,
        },
    ];
    for c in cases {
        let w = world().await;
        let row = job(&w, "c1").await;
        age(&w, row.id, c.age_secs).await;
        w.fake.script_observations(row.id, vec![c.obs.clone()]);
        if let Some(r) = &c.collect {
            w.fake.script_collect(row.id, vec![Ok(r.clone())]);
        }
        let report = background::reconcile(&w.deps).await.unwrap();
        if c.name.contains("adopt") {
            // The row is adopted by a supervisor (no start, no token); it keeps polling, so end it before the next case.
            assert_eq!(report.adopted, 1, "{}", c.name);
            assert!(w.deps.background.is_inflight(row.id), "{}", c.name);
            task::admin_cancel_task(&w.pool, row.id, w.principal)
                .await
                .unwrap();
            idle(&w).await;
            assert_eq!(fresh(&w, row.id).await.status, TaskStatus::Cancelled);
            assert!(w.fake.started().is_empty(), "{}", c.name);
            continue;
        }
        let got = fresh(&w, row.id).await;
        match c.expect {
            Some((status, preview)) => {
                assert_eq!(got.status, status, "{}", c.name);
                assert!(
                    got.result_preview.as_deref().unwrap().contains(preview),
                    "{}: {:?}",
                    c.name,
                    got.result_preview
                );
            }
            None => {
                assert_eq!(got.status, TaskStatus::Running, "{}: untouched", c.name);
                assert!(
                    w.fake.deleted().is_empty(),
                    "{}: the reconciler deletes nothing",
                    c.name
                );
            }
        }
        if c.name == "7 finished NOT fed" {
            assert!(
                w.fake.collected().is_empty(),
                "SD9: a result for an invocation that was never fed is never collected"
            );
        }
        assert!(
            w.fake.started().is_empty(),
            "{}: the reconciler never starts a Job or mints a token (f)",
            c.name
        );
    }
}

#[tokio::test]
async fn a_running_fed_job_is_adopted_without_a_start_or_a_token_and_completes_later() {
    let w = world().await;
    let row = job(&w, "c1").await;
    w.fake
        .script_observations(row.id, vec![Ok(BgObservation::Running { fed: true })]);
    let report = background::reconcile(&w.deps).await.unwrap();
    assert_eq!(report.adopted, 1);
    assert!(
        w.deps.background.is_inflight(row.id),
        "registered before the supervisor was spawned"
    );
    assert!(
        w.fake.started().is_empty(),
        "mutation 28: an adopted Job is never re-started and no token is minted"
    );
    // A second reconcile finds it in the set and does not double-drive it.
    assert_eq!(background::reconcile(&w.deps).await.unwrap().adopted, 0);
    // It finishes later.
    w.fake.script_observations(row.id, vec![Ok(finished())]);
    w.fake
        .script_collect(row.id, vec![Ok(ok_result("adopted result"))]);
    idle(&w).await;
    assert_eq!(fresh(&w, row.id).await.status, TaskStatus::Completed);
}

#[tokio::test]
async fn a_row_in_the_inflight_set_is_skipped_and_a_double_completion_leaves_one_result_and_one_follow_up(
) {
    let w = world().await;
    let row = job(&w, "c1").await;
    w.fake
        .script_observations(row.id, vec![Ok(BgObservation::Missing)]);
    let guard = w.deps.background.register(row.id).unwrap();
    background::reconcile(&w.deps).await.unwrap();
    assert_eq!(
        fresh(&w, row.id).await.status,
        TaskStatus::Running,
        "an in-flight row is the supervisor's"
    );
    assert_eq!(w.fake.observed(row.id), 0);
    drop(guard);
    // Positive control: out of the set, the same observation fails the row.
    background::reconcile(&w.deps).await.unwrap();
    assert_eq!(fresh(&w, row.id).await.status, TaskStatus::Failed);
    // Double completion: the supervisor and the reconciler both finish the same row; the first result wins.
    let row2 = job(&w, "c2").await;
    assert!(background::finish(&w.pool, &row2, ok_result("first")).await);
    assert!(
        !background::finish(&w.pool, &row2, ok_result("second")).await,
        "first-result-wins: harmless"
    );
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&w.deps))
        .await
        .unwrap();
    assert_eq!(
        out.iter().filter(|(id, _)| *id == row2.id).count(),
        1,
        "exactly one follow-up"
    );
    // Both `row` (failed above) and `row2` are delivered this tick, in either order: find row2's request by its id.
    let reqs = w.llm.requests();
    let req = reqs
        .iter()
        .find(|r| format!("{r:?}").contains(&tool_use_id(row2.id)))
        .expect("row2's follow-up request");
    assert!(result_text(req, &tool_use_id(row2.id)).contains("first"));
}

#[tokio::test]
async fn finish_gives_up_quietly_when_the_database_keeps_failing() {
    let w = world().await;
    let row = job(&w, "c1").await;
    w.pool.close().await;
    let ok = background::finish_with(&w.pool, &row, ok_result("x"), &[Duration::ZERO; 3]).await;
    assert!(
        !ok,
        "all attempts failed: the supervisor returns and the reconciler re-collects later"
    );
}

/// Every ending path flips the row; the reaper deletes the Job exactly once; a re-registration does not cancel.
#[tokio::test]
async fn each_ending_path_ends_in_exactly_one_delete_by_the_reaper_and_a_reregistration_cancels_nothing(
) {
    let w = world().await;
    insert_background_tool(&w.pool, "gone_tool", 60, json!({})).await;
    insert_background_tool(&w.pool, "plain_now", 60, json!({})).await;
    let tool_cancel = job(&w, "c-0").await;
    let admin_cancel = job(&w, "c-1").await;
    let timeout = job(&w, "c-2").await;
    let conversation = job(&w, "c-3").await;
    let gone = create_job_row(&w.pool, w.principal, "chan-1", "c-4", "gone_tool", None).await;
    let plain = create_job_row(&w.pool, w.principal, "chan-1", "c-5", "plain_now", None).await;
    let keep = job(&w, "c-keep").await;
    // 1. the model's cancel_task, 2. the admin DELETE, 3. the deadline (the sweeper), 4. the conversation trigger,
    // 5. the tool's manifest removed, 6. `background` no longer declared.
    task::cancel_owned_task(&w.pool, w.principal, "chan-1", "c-0", tool_cancel.id)
        .await
        .unwrap();
    task::admin_cancel_task(&w.pool, admin_cancel.id, w.principal)
        .await
        .unwrap();
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(timeout.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM conversation WHERE conversation_ref = 'c-3'")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM tool_manifest WHERE name = 'gone_tool'")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE tool_manifest SET background_deadline_seconds = NULL WHERE name = 'plain_now'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    // The control: a re-registration with a NEW image, timeout and uses leaves a declared tool's job running.
    sqlx::query("UPDATE tool_manifest SET image = $1, timeout_seconds = 10, uses = '{\"llm\":true}'::jsonb WHERE name = 'slow'")
        .bind(format!("registry.example/slow@sha256:{}", "1".repeat(64))).execute(&w.pool).await.unwrap();
    let report = kubeclaw_coordinator::task::sweep::sweep(&w.deps)
        .await
        .unwrap();
    assert_eq!(report.timed_out, 1);
    assert_eq!(
        report.tool_removed, 2,
        "the removed tool and the undeclared tool (mutation 26)"
    );
    assert_eq!(
        fresh(&w, gone.id).await.cancelled_by.as_deref(),
        Some("system:tool_removed")
    );
    assert_eq!(
        fresh(&w, plain.id).await.cancelled_by.as_deref(),
        Some("system:background_undeclared")
    );
    assert_eq!(
        fresh(&w, conversation.id).await.cancelled_by.as_deref(),
        Some("system:conversation_deleted")
    );
    assert_eq!(fresh(&w, timeout.id).await.status, TaskStatus::TimedOut);
    assert_eq!(
        fresh(&w, keep.id).await.status,
        TaskStatus::Running,
        "a re-registration with a new digest / timeout / uses cancels nothing"
    );
    assert_eq!(background::reap(&w.deps).await.unwrap().failed, 0);
    let ended = [
        tool_cancel.id,
        admin_cancel.id,
        timeout.id,
        conversation.id,
        gone.id,
        plain.id,
    ];
    for id in ended {
        assert_eq!(
            count(&w.fake.deleted(), id),
            1,
            "{id:?}: exactly one delete"
        );
        assert!(reaped(&w, id).await);
    }
    assert_eq!(
        count(&w.fake.deleted(), keep.id),
        0,
        "the running job is not touched"
    );
    // A second reap deletes nothing more.
    background::reap(&w.deps).await.unwrap();
    for id in ended {
        assert_eq!(count(&w.fake.deleted(), id), 1);
    }
}

#[tokio::test]
async fn the_reaper_retries_a_failed_delete_treats_404_as_reaped_and_never_sends_a_born_cancelled_row(
) {
    let w = world().await;
    let flaky = job(&w, "c1").await;
    let never_created = job(&w, "c2").await;
    let born = create_job_row(&w.pool, w.principal, "chan-1", "c3", "slow", Some("quota")).await;
    for id in [flaky.id, never_created.id] {
        task::admin_cancel_task(&w.pool, id, w.principal)
            .await
            .unwrap();
    }
    w.fake.script_delete(
        flaky.id,
        vec![FakeDelete::Error("500".into()), FakeDelete::Deleted],
    );
    w.fake
        .script_delete(never_created.id, vec![FakeDelete::NotFound]);
    let first = background::reap(&w.deps).await.unwrap();
    assert_eq!((first.reaped, first.failed), (1, 1));
    assert!(
        !reaped(&w, flaky.id).await,
        "a 500 leaves job_reaped_at NULL (mutation 12)"
    );
    assert!(
        reaped(&w, never_created.id).await,
        "404 = reaped, the Job never existed or is gone (mutation 11)"
    );
    let second = background::reap(&w.deps).await.unwrap();
    assert_eq!((second.reaped, second.failed), (1, 0));
    assert!(reaped(&w, flaky.id).await);
    assert_eq!(
        count(&w.fake.deleted(), flaky.id),
        2,
        "retried on the next tick"
    );
    assert_eq!(
        count(&w.fake.deleted(), born.id),
        0,
        "a born-cancelled row never reaches the runner"
    );
    assert!(reaped(&w, born.id).await);
}

#[tokio::test]
async fn one_tick_adopts_finishes_reaps_and_delivers_after_a_restart() {
    // A restart: no supervisor, a running row whose Job already finished. One tick completes it and deletes the Job
    // (sweep -> deliver -> reconcile -> reap: Kubernetes work is last so it can never delay a delivery); the NEXT tick
    // delivers the follow-up.
    let w = world().await;
    let row = job(&w, "c1").await;
    w.fake.script_observations(row.id, vec![Ok(finished())]);
    w.fake
        .script_collect(row.id, vec![Ok(ok_result("after the restart"))]);
    let first = tokio::time::timeout(HANG, task_tick_and_wait(&w.deps))
        .await
        .unwrap();
    assert!(first.is_empty(), "nothing was ready when the tick began");
    assert_eq!(fresh(&w, row.id).await.status, TaskStatus::Completed);
    assert_eq!(count(&w.fake.deleted(), row.id), 1);
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&w.deps))
        .await
        .unwrap();
    assert_eq!(out, vec![(row.id, DeliveryOutcome::Started)]);
    assert!(w.fake.started().is_empty());
    assert_eq!(count(&w.fake.deleted(), row.id), 1, "deleted once");
    assert!(result_text(&w.llm.requests()[0], &tool_use_id(row.id)).contains("after the restart"));
}

/// Pre-flight F14: a terminal row whose supervisor is still in flight (it may be inside `start_background`) is not reaped.
#[tokio::test]
async fn the_reaper_skips_a_row_whose_supervisor_is_still_in_flight() {
    let w = world().await;
    let row = job(&w, "c1").await;
    task::admin_cancel_task(&w.pool, row.id, w.principal)
        .await
        .unwrap();
    let guard = w.deps.background.register(row.id).unwrap();
    let r = background::reap(&w.deps).await.unwrap();
    assert_eq!((r.reaped, r.failed), (0, 0));
    assert!(w.fake.deleted().is_empty() && !reaped(&w, row.id).await);
    drop(guard);
    assert_eq!(background::reap(&w.deps).await.unwrap().reaped, 1);
    assert_eq!(count(&w.fake.deleted(), row.id), 1);
}

/// Disabling a user ends their running Jobs: the sweeper cancels the row (`system:principal_disabled`, audited) and the
/// reaper then deletes the Job exactly once (final review, risk 199).
#[tokio::test]
async fn disabling_the_principal_cancels_their_running_job_and_the_reaper_deletes_it_once() {
    let w = world().await;
    let row = job(&w, "c1").await;
    let report = kubeclaw_coordinator::task::sweep::sweep(&w.deps)
        .await
        .unwrap();
    assert_eq!(
        report.principal_disabled, 0,
        "positive control: an active user's job runs on"
    );
    assert_eq!(fresh(&w, row.id).await.status, TaskStatus::Running);
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.principal.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let report = kubeclaw_coordinator::task::sweep::sweep(&w.deps)
        .await
        .unwrap();
    assert_eq!(report.principal_disabled, 1);
    let r = fresh(&w, row.id).await;
    assert_eq!(
        (r.status, r.cancelled_by.as_deref()),
        (TaskStatus::Cancelled, Some("system:principal_disabled"))
    );
    background::reap(&w.deps).await.unwrap();
    assert_eq!(count(&w.fake.deleted(), row.id), 1);
    assert!(reaped(&w, row.id).await);
    background::reap(&w.deps).await.unwrap();
    assert_eq!(count(&w.fake.deleted(), row.id), 1, "never deleted twice");
}

fn tiny_bounds() -> RunnerBounds {
    RunnerBounds {
        call: Duration::from_millis(200),
        collect: Duration::from_millis(200),
        tick_budget: Duration::from_millis(450),
    }
}

/// Final review #3: a degraded Kubernetes API (calls that never return) must not stall the shared tick. Every runner
/// call is bounded, reconcile and reap obey the tick budget, and G5b/G5c delivery runs BEFORE them, so a ready result
/// is still delivered in the same tick.
#[tokio::test]
async fn hung_runner_calls_never_stall_a_tick_and_delivery_still_happens_in_it() {
    let w = world_bounded(300, 2, tiny_bounds()).await;
    let ready = completed_task(
        &w.pool,
        w.principal,
        "c1",
        "ready",
        json!([{"type": "text", "text": "done"}]),
        false,
    )
    .await;
    let observing = job(&w, "c-obs").await;
    w.fake.hang_observe(observing.id);
    let collecting = job(&w, "c-col").await;
    w.fake
        .script_observations(collecting.id, vec![Ok(finished())]);
    w.fake.hang_collect(collecting.id);
    let cancelled = job(&w, "c-del").await;
    task::admin_cancel_task(&w.pool, cancelled.id, w.principal)
        .await
        .unwrap();
    w.fake.hang_delete(cancelled.id);
    let started = std::time::Instant::now();
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&w.deps))
        .await
        .expect("the tick must return");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "bounded by the tick budget, took {:?}",
        started.elapsed()
    );
    assert_eq!(
        out,
        vec![(ready.id, DeliveryOutcome::Started)],
        "delivery is not delayed by the hung runner"
    );
    // Nothing was decided from a failed measurement.
    for id in [observing.id, collecting.id] {
        assert_eq!(fresh(&w, id).await.status, TaskStatus::Running);
    }
    assert!(
        !reaped(&w, cancelled.id).await,
        "a timed-out delete is a failed delete"
    );
    // The next tick tries again (nothing was marked done).
    let before = w.fake.deleted().len();
    tokio::time::timeout(HANG, task_tick_and_wait(&w.deps))
        .await
        .unwrap();
    assert!(w.fake.deleted().len() > before, "the delete is retried");
}

#[tokio::test]
async fn reconcile_stops_at_the_tick_budget_and_leaves_the_rest_for_the_next_tick() {
    let w = world_bounded(300, 2, tiny_bounds()).await;
    let mut ids = Vec::new();
    for i in 0..6 {
        let r = job(&w, &format!("c{i}")).await;
        w.fake.hang_observe(r.id);
        ids.push(r.id);
    }
    let started = std::time::Instant::now();
    background::reconcile(&w.deps).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    let observed: usize = ids.iter().map(|id| w.fake.observed(*id)).sum();
    assert!(
        (1..6).contains(&observed),
        "the budget (450 ms) covers 1-3 hung calls of 200 ms, not all six: {observed}"
    );
}

/// The supervisor treats a hung observation as a failed one: it retries, never decides.
#[tokio::test]
async fn a_hung_observation_in_a_supervisor_is_retried_not_decided() {
    let w = world_bounded(300, 2, tiny_bounds()).await;
    let row = job(&w, "c1").await;
    w.fake.hang_observe(row.id);
    adopt(&w, row.clone());
    tokio::time::timeout(HANG, async {
        while w.fake.observed(row.id) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a second observation after the first timed out");
    assert_eq!(fresh(&w, row.id).await.status, TaskStatus::Running);
    task::admin_cancel_task(&w.pool, row.id, w.principal)
        .await
        .unwrap();
    idle(&w).await;
}

/// A panic inside a real supervisor is contained: the in-flight guard drops (so the reconciler can adopt the row again) and
/// the row is left running, undecided.
#[tokio::test]
async fn a_panicking_supervisor_releases_its_in_flight_slot_and_leaves_the_row_for_the_reconciler()
{
    let w = world().await;
    let row = job(&w, "c1").await;
    w.fake.panic_on_observe(row.id);
    adopt(&w, row.clone());
    idle(&w).await; // returns only because the guard was dropped by the unwinding supervisor
    assert!(!w.deps.background.is_inflight(row.id));
    assert_eq!(fresh(&w, row.id).await.status, TaskStatus::Running);
    assert_eq!(w.fake.observed(row.id), 1);
}

/// One database error marking a row reaped must not abort the batch: the rows behind it are still reaped, and the failed
/// one is retried (its delete is idempotent) on the next tick.
#[tokio::test]
async fn a_database_error_marking_one_row_reaped_does_not_abort_the_reap_batch() {
    let w = world().await;
    let bad = job(&w, "c-bad").await;
    let good = job(&w, "c-good").await;
    for r in [&bad, &good] {
        task::admin_cancel_task(&w.pool, r.id, w.principal)
            .await
            .unwrap();
    }
    age(&w, bad.id, 100).await; // oldest first: `bad` is at the head of the batch
    sqlx::query(
        "CREATE FUNCTION refuse_reap() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'refused'; END $$",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query(&format!(
        "CREATE TRIGGER refuse BEFORE UPDATE OF job_reaped_at ON task FOR EACH ROW \
         WHEN (NEW.id = '{}' AND NEW.job_reaped_at IS NOT NULL) EXECUTE FUNCTION refuse_reap()",
        bad.id.0
    ))
    .execute(&w.pool)
    .await
    .unwrap();
    let report = background::reap(&w.deps).await.unwrap();
    assert_eq!((report.reaped, report.failed), (1, 1));
    assert!(
        reaped(&w, good.id).await,
        "the row behind the failing one was reaped"
    );
    assert!(!reaped(&w, bad.id).await);
    sqlx::query("DROP TRIGGER refuse ON task")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        background::reap(&w.deps).await.unwrap().reaped,
        1,
        "retried next tick"
    );
    assert!(reaped(&w, bad.id).await);
}
