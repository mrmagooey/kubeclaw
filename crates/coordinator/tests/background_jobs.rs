//! G5c start sequence (docs/specs/2026-10-07-v2-background-tool-jobs.md §5): a real `run_turn` with a scripted LLM
//! calling a background tool, a real Postgres and the FakeJobRunner. The turn never waits; every pre-Job gate runs
//! first; the cap is counted from the database.
mod common;

use common::*;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::{BgObservation, JobResult};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::background_text::*;
use kubeclaw_coordinator::{run_turn, FakeCapability, FakeJobRunner, TurnDeps};
use kubeclaw_store::task::{self, TaskRow, TaskStatus};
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
    sink: Arc<RecordingSink>,
}

fn cfg(max_jobs: i64, max_deadline: u64) -> BackgroundConfig {
    BackgroundConfig {
        max_jobs,
        max_deadline_seconds: max_deadline,
        poll_interval: Duration::from_millis(10),
        ..BackgroundConfig::default()
    }
}

/// alice on `chan-1` granted `tool:slow` (background 3600 s, `timeout_seconds` 30) and the foreground tool `fg`.
async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_background_tool(&pool, "slow", 3600, json!({})).await;
    insert_tool(&pool, "fg").await;
    for tool in ["tool:slow", "tool:fg"] {
        grant_both(&pool, &t.principal, "chan-1", tool).await;
    }
    let mut canned = HashMap::new();
    canned.insert(
        "fg".to_string(),
        JobResult::Ok(json!({"content": [{"type": "text", "text": "fg-out"}], "isError": false})),
    );
    W {
        pool,
        _g: g,
        principal: t.principal,
        fake: Arc::new(FakeJobRunner::new(canned)),
        sink: Arc::new(RecordingSink::default()),
    }
}

fn deps(w: &W, llm: Arc<FakeLlm>, config: BackgroundConfig) -> TurnDeps {
    let mut d = rich_deps(
        w.pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        w.sink.clone(),
    );
    d.jobs = w.fake.clone();
    d.background = Arc::new(BackgroundJobs::new(config));
    d
}

fn call(id: &str, name: &str, args: serde_json::Value) -> StreamEvent {
    StreamEvent::ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args,
    }
}

type Calls<'a> = &'a [(&'a str, &'a str, serde_json::Value)];

/// The LLM script: ONE assistant message making `calls` in a single batch, then "done".
fn script(calls: Calls<'_>) -> Arc<FakeLlm> {
    let mut first: Vec<StreamEvent> = calls
        .iter()
        .map(|(id, name, args)| call(id, name, args.clone()))
        .collect();
    first.push(StreamEvent::End {
        stop_reason: "tool_use".into(),
    });
    Arc::new(FakeLlm::scripted(vec![first, done()]))
}

/// What a turn left behind: the tool_result texts in call order, the turn id and the conversation ref.
struct Ran {
    texts: Vec<String>,
    turn_id: String,
    conv_ref: String,
}

/// Runs one turn in `(chan-1, conv_ref)` for alice with a prepared `TurnContext`.
async fn run_ctx(
    d: &TurnDeps,
    llm: &Arc<FakeLlm>,
    ctx: kubeclaw_coordinator::TurnContext,
    calls: Calls<'_>,
) -> Ran {
    let (turn_id, conv_ref) = (ctx.turn_id.0.clone(), ctx.conversation_ref.clone());
    tokio::time::timeout(HANG, run_turn(d, ctx, Some("go".into()), Vec::new()))
        .await
        .expect("run_turn must not hang")
        .expect("run_turn");
    let req = &llm.requests()[1];
    Ran {
        texts: calls
            .iter()
            .map(|(id, _, _)| result_text(req, id))
            .collect(),
        turn_id,
        conv_ref,
    }
}

async fn turn(w: &W, d: &TurnDeps, llm: &Arc<FakeLlm>, conv_ref: &str, calls: Calls<'_>) -> Ran {
    let ctx = turn_ctx(&w.pool, w.principal, "chan-1", conv_ref).await;
    run_ctx(d, llm, ctx, calls).await
}

async fn rows(pool: &PgPool) -> Vec<TaskRow> {
    let ids: Vec<uuid::Uuid> =
        sqlx::query_scalar("SELECT id FROM task WHERE source = 'job' ORDER BY created_at, id")
            .fetch_all(pool)
            .await
            .unwrap();
    let mut out = Vec::new();
    for id in ids {
        out.push(
            task::get_task(pool, task::TaskId(id))
                .await
                .unwrap()
                .unwrap(),
        );
    }
    out
}

/// Scripts every job row to finish with `ok`, then waits for the supervisors to drain.
async fn finish_all(w: &W, d: &TurnDeps) {
    for r in rows(&w.pool).await {
        w.fake.script_observations(
            r.id,
            vec![Ok(BgObservation::Finished {
                exit_code: 0,
                reason: None,
                fed: true,
            })],
        );
        w.fake.script_collect(
            r.id,
            vec![Ok(JobResult::Ok(
                json!({"content": [{"type": "text", "text": "ok"}], "isError": false}),
            ))],
        );
    }
    tokio::time::timeout(HANG, d.background.wait_idle())
        .await
        .expect("supervisors drain");
}

fn exp_of(token: &str) -> i64 {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let payload = URL_SAFE_NO_PAD
        .decode(token.split('.').nth(1).unwrap())
        .unwrap();
    serde_json::from_slice::<serde_json::Value>(&payload).unwrap()["exp"]
        .as_i64()
        .unwrap()
}

#[tokio::test]
async fn a_background_tool_call_returns_the_handle_at_once_creates_one_job_row_and_the_turn_ends_normally(
) {
    let w = world().await;
    // ONE batch: the background tool AND a foreground tool (positive control: `run` is still used for `fg`).
    let calls = [("c-bg", "slow", json!({"x": 1})), ("c-fg", "fg", json!({}))];
    let llm = script(&calls);
    let d = deps(&w, llm.clone(), cfg(32, 86_400));
    let ran = turn(&w, &d, &llm, "c1", &calls).await;
    let r = rows(&w.pool).await;
    assert_eq!(r.len(), 1, "exactly one job row");
    let row = &r[0];
    assert_eq!(
        ran.texts[0],
        job_started(&row.id.0.to_string(), "slow"),
        "the exact started text"
    );
    assert_eq!(
        ran.texts[1], "fg-out",
        "the foreground tool in the same batch still returns inline"
    );
    assert_eq!(w.fake.received_for("fg").len(), 1);
    assert!(
        w.fake.received_for("slow").is_empty(),
        "a background tool never goes through `run`"
    );
    // The row is bound to the pinned context.
    assert_eq!(
        (row.source.as_str(), row.capability.as_str()),
        ("job", "slow")
    );
    assert_eq!(row.external_id, task::job_external_id(row.id.0));
    assert_eq!(
        (
            row.principal,
            row.channel_instance.as_str(),
            row.conversation_ref.as_str()
        ),
        (w.principal, "chan-1", "c1")
    );
    assert_eq!(row.origin_turn_id, ran.turn_id);
    assert_eq!(row.description, "background tool slow");
    assert_eq!(
        row.status,
        TaskStatus::Running,
        "the turn ending does not end the task"
    );
    let secs: i64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM deadline_at - created_at)::bigint FROM task WHERE id = $1",
    )
    .bind(row.id.0)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        secs, 3600,
        "min(manifest 3600, ceiling 86400); timeout_seconds (30) is ignored"
    );
    assert!(w.sink.last_end().error.is_none(), "the turn ended normally");
    // Audited as created, via the TOOL.
    let via: Option<String> = sqlx::query_scalar(
        "SELECT via FROM authz_audit WHERE resource = $1 AND reason = 'task created'",
    )
    .bind(format!("task:{}", row.id.0))
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(via.as_deref(), Some("tool:slow"));
    // The supervisor was handed exactly what the turn minted.
    finish_all(&w, &d).await;
    let started = w.fake.started();
    assert_eq!(started.len(), 1);
    let s = &started[0];
    assert_eq!(
        (s.task, s.tool.as_str(), s.principal, s.deadline_seconds),
        (row.id, "slow", w.principal, 3600)
    );
    assert_eq!(s.inv.arguments, json!({"x": 1}));
    assert_eq!(s.inv.turn_id, ran.turn_id);
    assert_eq!(
        (s.delegation.as_deref(), s.identity.as_deref()),
        (None, None),
        "no uses / identity_claims -> no tokens"
    );
    assert_eq!(
        task::get_task(&w.pool, row.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Completed
    );
}

/// One gate case: `setup_sql(principal)` is executed on a fresh world, `mutate` edits the deps, `blank_conv_ref` blanks
/// the context's conversation_ref. Returns (the model-visible text, job rows, runner starts).
async fn gate_case(
    setup_sql: impl FnOnce(uuid::Uuid) -> String,
    mutate: impl FnOnce(&mut TurnDeps),
    blank_conv_ref: bool,
) -> (String, usize, usize) {
    let w = world().await;
    sqlx::query(&setup_sql(w.principal.0))
        .execute(&w.pool)
        .await
        .unwrap();
    let calls = [("c1", "slow", json!({}))];
    let llm = script(&calls);
    let mut d = deps(&w, llm.clone(), cfg(32, 86_400));
    mutate(&mut d);
    let mut ctx = turn_ctx(&w.pool, w.principal, "chan-1", "c1").await;
    if blank_conv_ref {
        ctx.conversation_ref = String::new();
    }
    let ran = run_ctx(&d, &llm, ctx, &calls).await;
    let n = rows(&w.pool).await.len();
    let _ = tokio::time::timeout(Duration::from_secs(5), d.background.wait_idle()).await; // a started supervisor is still polling
    (ran.texts[0].clone(), n, w.fake.started().len())
}

/// Each gate refuses with NO row and the runner never called; the identical call with the gate satisfied starts a job.
#[tokio::test]
async fn every_pre_job_gate_refuses_with_no_row_and_no_runner_call_and_its_control_starts_a_job() {
    // 1. tool_invocation quota exhausted.
    let (t, n, s) = gate_case(
        |p| format!("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ('{p}', 'tool_invocation', 0, 1, 0)"),
        |_| {}, false,
    ).await;
    assert!(t.starts_with("quota exceeded for tool_invocation"), "{t}");
    assert_eq!((n, s), (0, 0));
    // 2. tool:slow not granted: the tool is not even visible to the model.
    let (t, n, s) = gate_case(|_| "DELETE FROM role_binding".into(), |_| {}, false).await;
    assert_eq!(t, "unknown tool slow");
    assert_eq!((n, s), (0, 0));
    // 3. D0: a declared credential the user lacks.
    let (t, n, s) = gate_case(
        |_| "UPDATE tool_manifest SET credentials = '{cred-x}' WHERE name = 'slow'".into(),
        |_| {},
        false,
    )
    .await;
    assert!(
        t.contains("is not permitted to use credential(s) cred-x"),
        "{t}"
    );
    assert_eq!((n, s), (0, 0));
    // 4. Delegation mint failure (a blank conversation_ref breaks the task-mode shape rule).
    let (t, n, s) = gate_case(
        |_| "UPDATE tool_manifest SET uses = '{\"llm\":true}'::jsonb WHERE name = 'slow'".into(),
        |_| {},
        true,
    )
    .await;
    assert!(
        t.contains("could not be run: delegation unavailable for this turn"),
        "{t}"
    );
    assert_eq!(
        (n, s),
        (0, 0),
        "SD2: tokens are minted BEFORE the row, so a mint failure leaves no row and no cap slot"
    );
    // 5. Identity mint failure (identity_claims declared, no keyring).
    let (t, n, s) = gate_case(
        |_| "UPDATE tool_manifest SET identity_claims = '{\"email\":true}'::jsonb WHERE name = 'slow'".into(),
        |d| d.keyring = None, false,
    ).await;
    assert!(t.contains("identity unavailable for this turn"), "{t}");
    assert_eq!((n, s), (0, 0));
    // CONTROL: the same call with every gate satisfied starts a job.
    let (t, n, s) = gate_case(|_| "SELECT 1".into(), |_| {}, false).await;
    assert!(
        t.starts_with("task ") && t.ends_with("started: background tool slow"),
        "{t}"
    );
    assert_eq!((n, s), (1, 1));
}

#[tokio::test]
async fn the_task_create_quota_the_per_principal_limit_and_the_global_cap_each_refuse_with_their_own_text(
) {
    let calls = [("c1", "slow", json!({}))];
    // task_create exhausted -> a born-cancelled, born-reaped row, runner never called.
    let w = world().await;
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'task_create', 0, 1, 0)")
        .bind(w.principal.0).execute(&w.pool).await.unwrap();
    let llm = script(&calls);
    let d = deps(&w, llm.clone(), cfg(32, 86_400));
    let ran = turn(&w, &d, &llm, "c1", &calls).await;
    assert_eq!(ran.texts[0], JOB_QUOTA_TEXT);
    let r = rows(&w.pool).await;
    assert_eq!(
        (r.len(), r[0].status, r[0].cancelled_by.as_deref()),
        (1, TaskStatus::Cancelled, Some("system:quota"))
    );
    let reaped: bool =
        sqlx::query_scalar("SELECT job_reaped_at IS NOT NULL FROM task WHERE id = $1")
            .bind(r[0].id.0)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(reaped && w.fake.started().is_empty());

    // The 21st running task of a principal (capability tasks count) -> JOB_LIMIT_TEXT.
    let w = world().await;
    for i in 0..20 {
        running_task(&w.pool, w.principal, "c1", &format!("cap-{i}")).await;
    }
    let llm = script(&calls);
    let d = deps(&w, llm.clone(), cfg(32, 86_400));
    let ran = turn(&w, &d, &llm, "c1", &calls).await;
    assert_eq!(ran.texts[0], JOB_LIMIT_TEXT);
    assert!(w.fake.started().is_empty());

    // Global cap 2: two starts succeed, the third is JOB_CAPACITY_TEXT with NO row and its task_create token spent.
    let w = world().await;
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'task_create', 10, 10, 0)")
        .bind(w.principal.0).execute(&w.pool).await.unwrap();
    let mut last = String::new();
    for i in 0..3 {
        let llm = script(&calls);
        let d = deps(&w, llm.clone(), cfg(2, 86_400)); // one BackgroundJobs per turn is fine: the cap is counted from the database
        last = turn(&w, &d, &llm, &format!("cap-{i}"), &calls).await.texts[0].clone();
    }
    assert_eq!(last, JOB_CAPACITY_TEXT);
    assert_eq!(
        rows(&w.pool).await.len(),
        2,
        "NO row for the capped attempt"
    );
    assert_eq!(
        w.fake.started().len(),
        2,
        "the runner was never called for it"
    );
    let tokens: f64 = sqlx::query_scalar(
        "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'task_create'",
    )
    .bind(w.principal.0)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(
        (tokens - 7.0).abs() < 1e-9,
        "three attempts each spent one task_create token (documented, risk 201): {tokens}"
    );
    // After one running task ends the next start succeeds.
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:test', cancel_reason = 't' WHERE id = (SELECT id FROM task WHERE source = 'job' ORDER BY created_at LIMIT 1)")
        .execute(&w.pool).await.unwrap();
    let llm = script(&calls);
    let d = deps(&w, llm.clone(), cfg(2, 86_400));
    let ran = turn(&w, &d, &llm, "cap-3", &calls).await;
    assert!(ran.texts[0].starts_with("task "), "{}", ran.texts[0]);
}

#[tokio::test]
async fn the_cap_is_counted_from_the_database_so_a_restart_cannot_skew_it() {
    // Mutation 8: two RUNNING job rows already exist (as after a restart: this process has an EMPTY in-flight set).
    let w = world().await;
    create_job_row(&w.pool, w.principal, "chan-1", "r1", "slow", None).await;
    create_job_row(&w.pool, w.principal, "chan-1", "r2", "slow", None).await;
    let calls = [("c1", "slow", json!({}))];
    let llm = script(&calls);
    let d = deps(&w, llm.clone(), cfg(2, 86_400));
    for r in rows(&w.pool).await {
        assert!(!d.background.is_inflight(r.id));
    }
    assert_eq!(
        turn(&w, &d, &llm, "c1", &calls).await.texts[0],
        JOB_CAPACITY_TEXT
    );
    // Positive control: cap 3 admits.
    let llm = script(&calls);
    let d = deps(&w, llm.clone(), cfg(3, 86_400));
    let ran = turn(&w, &d, &llm, "c2", &calls).await;
    assert!(ran.texts[0].starts_with("task "), "{}", ran.texts[0]);
}

#[tokio::test]
async fn the_row_deadline_the_token_exp_and_the_delegation_exp_follow_the_ceiling() {
    // Manifest 3600 s, ceiling 60 s, uses.llm: the row, the Job deadline and the delegation's exp follow min(3600, 60) (+60 s).
    let w = world().await;
    sqlx::query("UPDATE tool_manifest SET uses = '{\"llm\":true}'::jsonb, timeout_seconds = 1 WHERE name = 'slow'").execute(&w.pool).await.unwrap();
    let calls = [("c1", "slow", json!({}))];
    let llm = script(&calls);
    let d = deps(&w, llm.clone(), cfg(32, 60));
    let ran = turn(&w, &d, &llm, "c1", &calls).await;
    finish_all(&w, &d).await;
    let row = &rows(&w.pool).await[0];
    let secs: i64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM deadline_at - created_at)::bigint FROM task WHERE id = $1",
    )
    .bind(row.id.0)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        secs, 60,
        "mutations 23/24: neither timeout_seconds (1) nor the manifest's 3600"
    );
    let s = &w.fake.started()[0];
    assert_eq!(s.deadline_seconds, 60);
    let tok = s.delegation.clone().expect("uses.llm -> a delegation");
    let claims = d.keyring.as_ref().unwrap().verify_delegation(&tok).unwrap();
    assert_eq!(
        (claims.via.as_str(), claims.depth, claims.epoch),
        ("tool:slow", 1, Some(0))
    );
    assert_eq!(claims.task_id, Some(row.id.0.to_string()));
    assert_eq!(
        claims.conversation_ref.as_deref(),
        Some(ran.conv_ref.as_str())
    );
    let remaining = exp_of(&tok) - chrono::Utc::now().timestamp();
    assert!(
        (remaining - 120).abs() <= 5,
        "mutation 18: exp = effective deadline (60) + 60 s, got {remaining}"
    );
}

#[tokio::test]
async fn a_tool_description_visible_to_the_model_carries_the_background_suffix() {
    let w = world().await;
    let calls = [("c1", "slow", json!({}))];
    let llm = script(&calls);
    let d = deps(&w, llm.clone(), cfg(32, 86_400));
    turn(&w, &d, &llm, "c1", &calls).await;
    let req = &llm.requests()[0];
    let desc = |name: &str| {
        req.tools
            .iter()
            .find(|t| t.name == name)
            .map(|t| t.description.clone())
            .unwrap()
    };
    assert!(desc("slow").ends_with(kubeclaw_coordinator::turn::tools::BACKGROUND_TOOL_SUFFIX));
    assert!(
        !desc("fg").contains("runs in the background"),
        "positive control"
    );
    finish_all(&w, &d).await;
}

#[tokio::test]
async fn a_reconciler_tick_between_the_row_insert_and_the_spawn_can_never_adopt_the_new_job() {
    // The id is registered in the in-flight set BEFORE `create_task` (SD1). The unscripted FakeJobRunner observes
    // `Running { fed: true }`, which the reconciler would ADOPT (a second supervisor) were the id not in the set.
    // A hammer ticks the reconciler for the whole duration of the turn (current-thread runtime: it runs at every
    // await of the start sequence, including the one between the insert and the spawn).
    let w = world().await;
    let calls = [("c1", "slow", json!({}))];
    let llm = script(&calls);
    let d = Arc::new(deps(&w, llm.clone(), cfg(32, 86_400)));
    let adopted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hammer = {
        let (d, adopted, stop) = (d.clone(), adopted.clone(), stop.clone());
        tokio::spawn(async move {
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let report = kubeclaw_coordinator::task::background::reconcile(&d)
                    .await
                    .expect("reconcile");
                adopted.fetch_add(
                    report.adopted + report.completed,
                    std::sync::atomic::Ordering::SeqCst,
                );
                tokio::task::yield_now().await;
            }
        })
    };
    let ran = turn(&w, &d, &llm, "c1", &calls).await;
    // Let the hammer tick a few more times against the now-running (still supervised) job.
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    hammer.await.unwrap();
    assert!(ran.texts[0].starts_with("task "), "{}", ran.texts[0]);
    assert_eq!(
        adopted.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the reconciler never adopted or finished the supervised job"
    );
    assert_eq!(
        w.fake.started().len(),
        1,
        "exactly one supervisor started the Job"
    );
    let row = &rows(&w.pool).await[0];
    assert!(
        d.background.is_inflight(row.id),
        "the supervisor still owns the running job"
    );
    finish_all(&w, &d).await;
}
