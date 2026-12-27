//! Subagent hardening, D1 (docs/specs/2026-11-23-v2-subagent-hardening.md): the depth of a turn and the chain limit.
//!
//! An inbound turn is depth 0; a follow-up turn is 1 + the largest `task.chain_depth` of the tasks it delivers (single or group, any
//! source); every task and run a turn creates records its depth; `start_agent` (and only it) is refused when the turn's depth is
//! greater than `KUBECLAW_AGENT_MAX_CHAIN_DEPTH`, BEFORE the per-turn slot and the `agent_run` quota are spent.
//!
//! The model is one provider: a run's requests (the subagent system prefix) answer `REPORT`, everything else is the scripted parent.
//! Follow-up depths are set by writing `task.chain_depth` on a seeded, completed task, then one tick delivers it. Every refusal test
//! has an accepted twin that differs only in the property under test.

mod common;

use async_trait::async_trait;
use common::{grant_both, insert_background_tool, rich_deps, result_text, slow_task_meta, task_world, tool, turn_ctx, RecordingSink};
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::tools::JoinTasksBuiltin;
use kubeclaw_coordinator::task::{task_tick_and_wait, task_tick_groups_and_wait};
use kubeclaw_coordinator::turn::agent::{CHAIN_LIMIT_REACHED, SYSTEM_PREFIX, TURN_LIMIT_REACHED};
use kubeclaw_coordinator::turn::control::{AgentRunLimits, TurnControl};
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::turn::{run_turn, TurnDeps, TurnKind};
use kubeclaw_coordinator::{CallResult, FakeCapability};
use kubeclaw_store::task::{self as store_task, TaskId};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const START: &str = "kubeclaw/start_agent";
const RUN: &str = "kubeclaw/run_agent";
const WAIT: Duration = Duration::from_secs(30);
const CHAN: &str = "chan-1";
const CONV: &str = "c1";

struct Model {
    parent: FakeLlm,
}

#[async_trait]
impl LlmProvider for Model {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if req.system.as_deref().is_some_and(|s| s.starts_with(SYSTEM_PREFIX)) {
            return Ok(Box::pin(futures::stream::iter(vec![
                Ok(StreamEvent::TextDelta("REPORT".to_string())),
                Ok(StreamEvent::End { stop_reason: "end_turn".into() }),
            ])));
        }
        self.parent.complete(req).await
    }
    fn supports_images(&self) -> bool {
        true
    }
}

fn text_turn(t: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }]
}

fn calls(list: &[(&str, &str, Value)]) -> Vec<StreamEvent> {
    let mut ev: Vec<StreamEvent> = list
        .iter()
        .map(|(id, name, args)| StreamEvent::ToolCall { id: id.to_string(), name: name.to_string(), arguments: args.clone() })
        .collect();
    ev.push(StreamEvent::End { stop_reason: "tool_use".into() });
    ev
}

fn agent_call<'a>(id: &'a str, tool: &'static str, task: &str) -> (&'a str, &'static str, Value) {
    (id, tool, json!({"profile": "general", "task": task}))
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    model: Arc<Model>,
    principal: PrincipalId,
    sink: Arc<RecordingSink>,
    cap: Arc<FakeCapability>,
}

fn limits(max_chain_depth: u32) -> AgentRunLimits {
    AgentRunLimits { max_chain_depth, ..AgentRunLimits::default() }
}

/// alice on `chan-1` / `c1`, granted `start_agent`, `run_agent`, the seeded `general` profile, the background tool `slow` and the
/// capability `echo` (tasks); the model answers `script` for the parent.
async fn world(script: Vec<Vec<StreamEvent>>, limits: AgentRunLimits) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_background_tool(&pool, "slow", 3600, json!({})).await;
    for r in ["tool:slow", "tool:kubeclaw/start_agent", "tool:kubeclaw/run_agent", "tool:kubeclaw/read_attachment", "agent:general"] {
        grant_both(&pool, &t.principal, CHAN, r).await;
    }
    let model = Arc::new(Model { parent: FakeLlm::scripted(script) });
    let cap = FakeCapability::new(
        vec![tool("slow_task")],
        HashMap::from([("slow_task".to_string(), CallResult { content: json!([{"type": "text", "text": "scan started"}]), is_error: false, structured_content: None })]),
    )
    .with_meta("slow_task", slow_task_meta("Inner-1", 3600, "inner scan"));
    let sink = Arc::new(RecordingSink::default());
    let cap = Arc::new(cap);
    let mut deps = rich_deps(pool.clone(), model.clone(), cap.clone(), sink.clone());
    deps.jobs = Arc::new(FakeJobRunner::new(HashMap::new()));
    deps.background = Arc::new(BackgroundJobs::new(Default::default()));
    deps.turn_control = Arc::new(TurnControl::new(Duration::from_secs(60)).with_agent_run_limits(limits));
    W { pool, _g: g, deps: Arc::new(deps), model, principal: t.principal, sink, cap }
}

async fn inbound(w: &W) {
    let ctx = turn_ctx(&w.pool, w.principal, CHAN, CONV).await;
    tokio::time::timeout(WAIT, run_turn(&w.deps, ctx, Some("hi".to_string()), Vec::new()))
        .await
        .expect("run_turn must not hang")
        .expect("run_turn");
}

async fn tick(w: &W) -> Vec<(TaskId, kubeclaw_coordinator::task::delivery::DeliveryOutcome)> {
    tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps)).await.expect("a tick must not hang")
}

fn text() -> Value {
    json!([{"type": "text", "text": "ok"}])
}

/// A completed `echo` task in `c1` whose recorded depth is `depth`: its delivery is the follow-up of depth `depth + 1`.
async fn seeded(w: &W, ext: &str, depth: i32) -> store_task::TaskRow {
    let row = common::completed_task(&w.pool, w.principal, CONV, ext, text(), false).await;
    set_depth(&w.pool, row.id, depth).await;
    row
}

async fn set_depth(pool: &PgPool, id: TaskId, depth: i32) {
    sqlx::query("UPDATE task SET chain_depth = $2 WHERE id = $1").bind(id.0).bind(depth).execute(pool).await.unwrap();
}

/// The depths recorded on the `source` tasks, oldest first.
async fn task_depths(pool: &PgPool, source: &str) -> Vec<i32> {
    sqlx::query_scalar("SELECT chain_depth FROM task WHERE source = $1 ORDER BY created_at, id").bind(source).fetch_all(pool).await.unwrap()
}

async fn run_depths(pool: &PgPool, mode: &str) -> Vec<i32> {
    sqlx::query_scalar("SELECT chain_depth FROM agent_run WHERE mode = $1 ORDER BY created_at, id").bind(mode).fetch_all(pool).await.unwrap()
}

/// What the parent saw as the result of its call `id`, in its last request.
fn parent_saw(w: &W, id: &str) -> String {
    result_text(w.model.parent.requests().last().expect("a parent request"), id)
}

/// A follow-up of `seeded_depth` whose model starts a background agent, `max` the chain limit. Returns the world after the tick.
async fn follow_up_starting_agent(seeded_depth: i32, max: u32) -> W {
    let w = world(vec![calls(&[agent_call("s1", START, "chain")]), text_turn("ok")], limits(max)).await;
    seeded(&w, "t1", seeded_depth).await;
    tick(&w).await;
    w
}

#[tokio::test]
async fn follow_up_depth_is_one_plus_the_max_of_delivered_tasks() {
    // Inbound: depth 0. A turn that delivers no task records 0 on its task and run (twin of every follow-up below).
    let w = world(vec![calls(&[agent_call("s1", START, "t")]), text_turn("ok")], limits(10)).await;
    inbound(&w).await;
    assert_eq!(task_depths(&w.pool, "agent").await, [0]);
    assert_eq!(run_depths(&w.pool, "background").await, [0]);

    // Single: the follow-up of a depth-2 task is depth 3, and what it starts records 3 on both rows.
    let w = follow_up_starting_agent(2, 10).await;
    assert_eq!(task_depths(&w.pool, "agent").await, [3]);
    assert_eq!(run_depths(&w.pool, "background").await, [3]);

    // Group, mixed sources: a capability task (1), a job (4), a capability task (0) delivered together: 1 + max = 5.
    let w = world(vec![calls(&[agent_call("s1", START, "from group")]), text_turn("ok")], limits(10)).await;
    let a = common::running_task(&w.pool, w.principal, CONV, "ga").await;
    let b = common::running_task(&w.pool, w.principal, CONV, "gb").await;
    let job = common::create_job_row(&w.pool, w.principal, CHAN, CONV, "slow", None).await;
    let join = JoinTasksBuiltin::new(w.pool.clone());
    let ctx = turn_ctx(&w.pool, w.principal, CHAN, CONV).await;
    join.call(&ctx, json!({"task_ids": [a.id.0.to_string(), b.id.0.to_string(), job.id.0.to_string()]}), CallMeta { group_size: 1 })
        .await
        .unwrap();
    for (row, depth) in [(&a, 1), (&b, 0), (&job, 4)] {
        set_depth(&w.pool, row.id, depth).await;
    }
    for ext in ["ga", "gb"] {
        store_task::complete_task(&w.pool, "capability", "echo", ext, &text(), false, store_task::ResultFiltered::None).await.unwrap();
    }
    store_task::complete_task(&w.pool, "job", "slow", &job.external_id, &text(), false, store_task::ResultFiltered::None).await.unwrap();
    let (_rows, groups) = tokio::time::timeout(WAIT, task_tick_groups_and_wait(&w.deps)).await.expect("a tick must not hang");
    assert_eq!(groups.len(), 1, "one group follow-up: {groups:?}");
    assert_eq!(task_depths(&w.pool, "agent").await, [5], "1 + max(1, 0, 4)");
    assert_eq!(run_depths(&w.pool, "background").await, [5]);
}

#[tokio::test]
async fn start_agent_is_refused_above_the_max_with_the_fixed_text() {
    assert_eq!(CHAIN_LIMIT_REACHED, "follow-up chain limit reached");
    // Max 3: a follow-up at depth 4 (a depth-3 task delivered) is refused, a follow-up at depth 3 is accepted.
    let refused = follow_up_starting_agent(3, 3).await;
    assert_eq!(parent_saw(&refused, "s1"), "follow-up chain limit reached");
    assert!(task_depths(&refused.pool, "agent").await.is_empty(), "a refused chain creates no task");
    assert!(run_depths(&refused.pool, "background").await.is_empty(), "and no run");
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'agent:general' AND principal = $1")
        .bind(refused.principal.0)
        .fetch_one(&refused.pool)
        .await
        .unwrap();
    assert!(audited >= 1, "the profile authorization of the refused call is audited under agent:<name>");

    let accepted = follow_up_starting_agent(2, 3).await;
    assert!(!parent_saw(&accepted, "s1").contains("chain limit"), "twin: depth 3 is at the limit, not above it");
    assert_eq!(task_depths(&accepted.pool, "agent").await, [3]);
}

#[tokio::test]
async fn max_zero_allows_inbound_and_refuses_follow_ups() {
    let w = world(vec![calls(&[agent_call("s1", START, "t")]), text_turn("ok")], limits(0)).await;
    inbound(&w).await;
    assert!(!parent_saw(&w, "s1").contains("chain limit"), "an inbound turn (depth 0) may start a run at max 0");
    assert_eq!(task_depths(&w.pool, "agent").await, [0]);

    let follow = follow_up_starting_agent(0, 0).await;
    assert_eq!(parent_saw(&follow, "s1"), CHAIN_LIMIT_REACHED, "any follow-up (depth >= 1) is refused at max 0");
    assert!(task_depths(&follow.pool, "agent").await.is_empty());
}

#[tokio::test]
async fn a_chain_through_a_job_task_is_still_counted() {
    // Max 1. F1 (a follow-up, depth 1) starts a background Job; the Job's follow-up is depth 2 and may not start an agent. A Job that
    // forgot its creator's depth (recorded 0) would make that follow-up depth 1 and launder the chain.
    let w = world(
        vec![
            calls(&[("j1", "slow", json!({}))]),
            text_turn("job started"),
            calls(&[agent_call("s1", START, "late")]),
            text_turn("ok"),
        ],
        limits(1),
    )
    .await;
    seeded(&w, "t1", 0).await;
    tick(&w).await; // F1: depth 1, starts the Job
    let job_depths = task_depths(&w.pool, "job").await;
    assert_eq!(job_depths, [1], "the Job records the depth of the turn that started it");
    let job: store_task::TaskRow = {
        let id: Uuid = sqlx::query_scalar("SELECT id FROM task WHERE source = 'job'").fetch_one(&w.pool).await.unwrap();
        store_task::get_task(&w.pool, TaskId(id)).await.unwrap().unwrap()
    };
    store_task::complete_task(&w.pool, "job", &job.capability, &job.external_id, &text(), false, store_task::ResultFiltered::None).await.unwrap();
    tick(&w).await; // F2: the Job's follow-up, depth 2
    assert_eq!(parent_saw(&w, "s1"), CHAIN_LIMIT_REACHED);
    assert!(task_depths(&w.pool, "agent").await.is_empty());
}

#[tokio::test]
async fn refused_chain_spends_no_slot_or_quota() {
    // One agent per turn and one agent_run token. The follow-up's first call is chain-refused; its second (`run_agent`, never
    // chain-checked) must still find the slot and the token.
    let script = |_: ()| vec![calls(&[agent_call("s1", START, "late"), agent_call("r1", RUN, "go")]), text_turn("ok")];
    let bucket = |w: &W| {
        let (pool, p) = (w.pool.clone(), w.principal.0);
        async move {
            sqlx::query(
                "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
                 VALUES ($1, NULL, 'agent_run', 1, 1, 0, now())",
            )
            .bind(p)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    let one_slot = |max| AgentRunLimits { max_per_turn: 1, max_chain_depth: max, ..AgentRunLimits::default() };

    let w = world(script(()), one_slot(0)).await;
    bucket(&w).await;
    seeded(&w, "t1", 0).await;
    tick(&w).await;
    assert_eq!(parent_saw(&w, "s1"), CHAIN_LIMIT_REACHED);
    let r1 = parent_saw(&w, "r1");
    assert!(r1.contains("REPORT"), "the slot and the token were still there: {r1}");

    // Twin: the same follow-up with room in the chain DOES spend the slot, so the second call is refused by the per-turn cap.
    let twin = world(script(()), one_slot(5)).await;
    bucket(&twin).await;
    seeded(&twin, "t1", 0).await;
    tick(&twin).await;
    assert!(!parent_saw(&twin, "s1").contains("chain limit"));
    assert_eq!(parent_saw(&twin, "r1"), TURN_LIMIT_REACHED, "an accepted start spends the slot");
}

#[tokio::test]
async fn run_agent_is_never_chain_checked() {
    // Max 0, a follow-up at depth 5: run_agent still runs, and its row records the depth for audit.
    let w = world(vec![calls(&[agent_call("r1", RUN, "go")]), text_turn("ok")], limits(0)).await;
    seeded(&w, "t1", 4).await;
    tick(&w).await;
    assert!(parent_saw(&w, "r1").contains("REPORT"), "{}", parent_saw(&w, "r1"));
    assert_eq!(run_depths(&w.pool, "foreground").await, [5]);
}

#[tokio::test]
async fn inner_attach_task_is_a_no_op_in_a_run() {
    // A capability result carrying a task handle starts a task in a parent turn; the same call inside a run starts none.
    for (kind, tasks) in [(TurnKind::Inbound, 1), (TurnKind::AgentRun { run: Uuid::new_v4(), user_present: false, depth: 0, nest: false, scope_task: None, budget_root: None }, 0)] {
        let w = world(vec![calls(&[("c1", "echo__slow_task", json!({}))]), text_turn("end")], limits(3)).await;
        let mut ctx = turn_ctx(&w.pool, w.principal, CHAN, CONV).await;
        ctx.kind = kind;
        tokio::time::timeout(WAIT, run_turn(&w.deps, ctx, Some("hi".to_string()), Vec::new())).await.unwrap().unwrap();
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE source = 'capability'").fetch_one(&w.pool).await.unwrap();
        assert_eq!(n, tasks);
    }
}

#[tokio::test]
async fn a_capability_task_started_in_a_follow_up_records_the_depth() {
    // The capability create site (task/create.rs): a follow-up of a depth-1 task is depth 2, and the task it starts records 2.
    let w = world(vec![calls(&[("c1", "echo__slow_task", json!({}))]), text_turn("ok")], limits(3)).await;
    let seeded = seeded(&w, "t1", 1).await;
    tick(&w).await;
    let started: Vec<i32> = sqlx::query_scalar("SELECT chain_depth FROM task WHERE source = 'capability' AND id <> $1 ORDER BY created_at")
        .bind(seeded.id.0)
        .fetch_all(&w.pool)
        .await
        .unwrap();
    assert_eq!(started, [2]);
}

/// The `kubeclaw/tasks_allowed` the capability received on its `slow_task` calls, in order.
fn tasks_allowed_seen(w: &W) -> Vec<Option<bool>> {
    w.cap.contexts().into_iter().filter(|(t, _)| t == "slow_task").map(|(_, c)| c.tasks_allowed).collect()
}

#[tokio::test]
async fn tasks_allowed_is_false_on_a_follow_up_past_the_chain_limit() {
    let script = || vec![calls(&[("c1", "echo__slow_task", json!({}))]), text_turn("ok")];
    // Past the limit (the follow-up of a depth-3 task is depth 4 under a limit of 3): the capability is told, and the start is refused.
    let w = world(script(), limits(3)).await;
    seeded(&w, "t1", 3).await;
    tick(&w).await;
    assert_eq!(tasks_allowed_seen(&w), [Some(false)]);
    assert_eq!(parent_saw(&w, "c1"), CHAIN_LIMIT_REACHED, "the start is refused, as the flag said");
    // Twin: at the limit the flag is true and the task starts.
    let twin = world(script(), limits(3)).await;
    seeded(&twin, "t1", 2).await;
    tick(&twin).await;
    assert_eq!(tasks_allowed_seen(&twin), [Some(true)]);
    assert!(parent_saw(&twin, "c1").contains("started"));
    // Twin: an inbound turn (depth 0) under limit 0.
    let inbound_w = world(script(), limits(0)).await;
    inbound(&inbound_w).await;
    assert_eq!(tasks_allowed_seen(&inbound_w), [Some(true)]);
}

#[tokio::test]
async fn tasks_allowed_is_false_when_the_service_principal_is_not_active() {
    let script = || vec![calls(&[("c1", "echo__slow_task", json!({}))]), text_turn("ok")];
    let w = world(script(), limits(3)).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE username = 'svc:echo'"#).execute(&w.pool).await.unwrap();
    inbound(&w).await;
    assert_eq!(tasks_allowed_seen(&w), [Some(false)]);
    assert_eq!(capability_tasks(&w.pool).await, 0, "no task was started");
    // Twin: the same world with the principal active.
    let twin = world(script(), limits(3)).await;
    inbound(&twin).await;
    assert_eq!(tasks_allowed_seen(&twin), [Some(true)]);
    assert_eq!(capability_tasks(&twin.pool).await, 1);
}

/// `(tool, code)` failures on the End of the last turn.
fn failures(w: &W) -> Vec<(String, String)> {
    w.sink.last_end().rich.tool_failures.iter().map(|f| (f.tool.clone(), f.code.clone())).collect()
}

async fn jobs(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task WHERE source = 'job'").fetch_one(pool).await.unwrap()
}

async fn chain_audits(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE verdict = 'deny' AND reason = 'chain_limit_reached' AND resource = 'capability:echo' AND verb = 'invoke'")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn capability_tasks(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task WHERE source = 'capability'").fetch_one(pool).await.unwrap()
}

/// One `task_create` token for alice, so a spent token is visible.
async fn one_task_create_token(w: &W) {
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, 'task_create', 1, 1, 0, now())",
    )
    .bind(w.principal.0)
    .execute(&w.pool)
    .await
    .unwrap();
}

async fn task_create_tokens(w: &W) -> f64 {
    sqlx::query_scalar("SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'task_create'")
        .bind(w.principal.0)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_job_start_from_a_follow_up_past_the_limit_is_refused_before_quota_and_row() {
    // Limit 3, follow-up of a depth-3 task is depth 4.
    let w = world(vec![calls(&[("j1", "slow", json!({}))]), text_turn("ok")], limits(3)).await;
    one_task_create_token(&w).await;
    seeded(&w, "t1", 3).await;
    tick(&w).await;
    assert_eq!(parent_saw(&w, "j1"), CHAIN_LIMIT_REACHED);
    assert_eq!(jobs(&w.pool).await, 0, "no row");
    assert_eq!(task_create_tokens(&w).await, 1.0, "no token spent");
    assert_eq!(failures(&w), [("slow".to_string(), "quota_exceeded".to_string())]);

    // Twin: a depth-3 follow-up (seeded depth 2) starts the Job and spends the token.
    let twin = world(vec![calls(&[("j1", "slow", json!({}))]), text_turn("ok")], limits(3)).await;
    one_task_create_token(&twin).await;
    seeded(&twin, "t1", 2).await;
    tick(&twin).await;
    assert_ne!(parent_saw(&twin, "j1"), CHAIN_LIMIT_REACHED);
    assert_eq!(jobs(&twin.pool).await, 1);
    assert_eq!(task_create_tokens(&twin).await, 0.0);
    assert!(failures(&twin).is_empty());
}

#[tokio::test]
async fn the_limit_zero_refuses_every_follow_up_and_allows_an_inbound_start() {
    let w = world(vec![calls(&[("j1", "slow", json!({}))]), text_turn("ok"), calls(&[("j2", "slow", json!({}))]), text_turn("ok")], limits(0)).await;
    inbound(&w).await;
    assert_eq!(jobs(&w.pool).await, 1, "an inbound turn (depth 0) starts a Job at limit 0");
    assert_ne!(parent_saw(&w, "j1"), CHAIN_LIMIT_REACHED);
    seeded(&w, "t1", 0).await;
    tick(&w).await;
    assert_eq!(parent_saw(&w, "j2"), CHAIN_LIMIT_REACHED);
    assert_eq!(jobs(&w.pool).await, 1, "the follow-up started nothing");
}

#[tokio::test]
async fn a_capability_task_past_the_limit_is_refused_and_the_result_is_replaced() {
    let script = || vec![calls(&[("c1", "echo__slow_task", json!({}))]), text_turn("ok")];
    let w = world(script(), limits(3)).await;
    one_task_create_token(&w).await;
    seeded(&w, "t1", 3).await;
    tick(&w).await;
    assert_eq!(parent_saw(&w, "c1"), CHAIN_LIMIT_REACHED, "the whole result is replaced");
    assert_eq!(capability_tasks(&w.pool).await, 1, "only the seeded task exists");
    assert_eq!(task_create_tokens(&w).await, 1.0, "no token spent");
    assert_eq!(failures(&w), [("echo__slow_task".to_string(), "quota_exceeded".to_string())]);
    assert_eq!(chain_audits(&w.pool).await, 1, "exactly one deny row for the refused start");

    // Twin: at the limit the task starts and the call is not a failure.
    let twin = world(script(), limits(3)).await;
    seeded(&twin, "t1", 2).await;
    tick(&twin).await;
    assert!(parent_saw(&twin, "c1").contains("started"), "{}", parent_saw(&twin, "c1"));
    assert_eq!(capability_tasks(&twin.pool).await, 2);
    assert_eq!(chain_audits(&twin.pool).await, 0, "no chain row at the limit");
    assert!(failures(&twin).is_empty());
}

#[tokio::test]
async fn a_duplicate_capability_retry_past_the_limit_answers_its_state() {
    let w = world(vec![calls(&[("c1", "echo__slow_task", json!({}))]), text_turn("ok"), calls(&[("c2", "echo__slow_task", json!({}))]), text_turn("ok")], limits(3)).await;
    seeded(&w, "t1", 1).await;
    tick(&w).await; // depth 2: starts task Inner-1
    assert!(parent_saw(&w, "c1").contains("started"));
    seeded(&w, "t2", 4).await;
    tick(&w).await; // depth 5: the same external id is a duplicate, answered before the chain check
    let saw = parent_saw(&w, "c2");
    assert!(saw.contains(" is ") && saw != CHAIN_LIMIT_REACHED, "{saw}");
}

#[tokio::test]
async fn one_follow_up_refuses_both_a_job_and_a_capability_start_past_the_limit() {
    // The depth comes from the stored rows: a world built after the rows were written (an empty `LiveTurns`) refuses.
    let w = world(vec![calls(&[("j1", "slow", json!({})), ("c1", "echo__slow_task", json!({}))]), text_turn("ok")], limits(1)).await;
    seeded(&w, "t1", 1).await;
    tick(&w).await;
    assert_eq!(parent_saw(&w, "j1"), CHAIN_LIMIT_REACHED);
    assert_eq!(parent_saw(&w, "c1"), CHAIN_LIMIT_REACHED);
    assert_eq!(chain_audits(&w.pool).await, 1, "the Job refusal wrote none; the capability one wrote one");
}

#[test]
fn execute_registers_the_run_with_run_live_depth() {
    // The registered depth of a run is not observable from outside (inner calls cannot create tasks), so pin the wiring: the whole
    // `live_turns.register(..)` call expression (to its balanced closing paren, the statement being a `match` that goes on) passes
    // `run_live_depth(`.
    let src = include_str!("../src/task/agent.rs");
    let at = src.find("live_turns.register(").expect("execute registers the run's live turn");
    let open = at + "live_turns.register".len();
    let mut depth = 0usize;
    let mut end = None;
    for (i, c) in src[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(open + i);
                    break;
                }
            }
            _ => {}
        }
    }
    let call = &src[at..end.expect("the register call is closed")];
    assert!(call.contains("run_live_depth("), "the run registers with its row's depth: {call}");
}

/// Stores `sha` as an attachment of the conversation `conv_ref` on `CHAN` (blob row plus a user message that carries it).
async fn attach_to(pool: &PgPool, conv_ref: &str, c: char, name: &str) -> String {
    attach_sha(pool, conv_ref, &c.to_string().repeat(64), name).await;
    handle_of(c)
}

async fn attach_sha(pool: &PgPool, conv_ref: &str, sha: &str, name: &str) {
    let sha = sha.to_string();
    kubeclaw_store::attachment::insert_blob(pool, CHAN, &sha, "application/pdf", 3, b"pdf").await.unwrap();
    let conv = kubeclaw_store::conversation::load_or_create_conversation(pool, CHAN, conv_ref).await.unwrap();
    kubeclaw_store::conversation::append_user_message_with_attachments(
        pool,
        conv,
        &json!([{"type": "kubeclaw_attachment", "sha256": sha, "mime": "application/pdf", "size": 3, "name": name}]),
        CHAN,
        &[sha.clone()],
        None,
    )
    .await
    .unwrap();
}

fn agent_call_with<'a>(id: &'a str, tool: &'static str, handles: &[&str]) -> (&'a str, &'static str, Value) {
    (id, tool, json!({"profile": "general", "task": "go", "attachments": handles}))
}

fn handle_of(c: char) -> String {
    format!("att_{}", c.to_string().repeat(12))
}

#[tokio::test]
async fn foreign_or_unknown_handle_is_refused_alike_and_spends_nothing() {
    // One agent per turn and one agent_run token: a refusal that spent either would make the accepted call (r3) fail.
    let (foreign, unknown, own) = (handle_of('b'), handle_of('c'), handle_of('a'));
    let script = vec![
        calls(&[
            agent_call_with("r1", RUN, &[&foreign]),
            agent_call_with("r2", RUN, &[&unknown]),
            agent_call_with("r3", RUN, &[&own]),
        ]),
        text_turn("ok"),
    ];
    let w = world(script, AgentRunLimits { max_per_turn: 1, ..AgentRunLimits::default() }).await;
    assert_eq!(attach_to(&w.pool, "room-b", 'b', "secret.pdf").await, foreign); // conversation B
    assert_eq!(attach_to(&w.pool, CONV, 'a', "mine\u{7}.pdf").await, own); // conversation A, the turn's
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, 'agent_run', 1, 1, 0, now())",
    )
    .bind(w.principal.0)
    .execute(&w.pool)
    .await
    .unwrap();
    inbound(&w).await;

    assert_eq!(parent_saw(&w, "r1"), "attachment not available", "another conversation's handle");
    assert_eq!(parent_saw(&w, "r2"), parent_saw(&w, "r1"), "an unknown handle gets the identical text");
    assert!(!parent_saw(&w, "r1").contains(&foreign) && !parent_saw(&w, "r2").contains(&unknown), "the handle is not echoed");
    let r3 = parent_saw(&w, "r3");
    assert!(r3.contains("REPORT"), "the slot and the token were still there: {r3}");

    // Only the accepted call made a row, and it stored the summary of A's own attachment.
    let rows: Vec<serde_json::Value> = sqlx::query_scalar("SELECT attachments FROM agent_run ORDER BY created_at").fetch_all(&w.pool).await.unwrap();
    assert_eq!(rows.len(), 1, "refused calls open no run");
    assert_eq!(
        rows[0],
        json!([{"handle": own, "sha256": "a".repeat(64), "mime": "application/pdf", "size": 3, "name": "mine.pdf"}])
    );
}

#[tokio::test]
async fn a_background_start_stores_its_attachments_too() {
    let own = handle_of('a');
    let w = world(vec![calls(&[agent_call_with("s1", START, &[&own])]), text_turn("ok")], limits(3)).await;
    attach_to(&w.pool, CONV, 'a', "mine.pdf").await;
    inbound(&w).await;
    let stored: Vec<serde_json::Value> = sqlx::query_scalar("SELECT attachments FROM agent_run WHERE mode = 'background'").fetch_all(&w.pool).await.unwrap();
    assert_eq!(stored.len(), 1, "{}", parent_saw(&w, "s1"));
    assert_eq!(stored[0][0]["handle"], own);
}

#[tokio::test]
async fn an_ambiguous_prefix_is_refused_with_the_same_text_and_spends_nothing() {
    let handle = handle_of('a');
    let w = world(vec![calls(&[agent_call_with("r1", RUN, &[&handle])]), text_turn("ok")], limits(3)).await;
    // Two blobs whose sha256 share the first 12 hex digits.
    attach_sha(&w.pool, CONV, &format!("{}{}", "a".repeat(12), "0".repeat(52)), "one.pdf").await;
    attach_sha(&w.pool, CONV, &format!("{}{}", "a".repeat(12), "1".repeat(52)), "two.pdf").await;
    inbound(&w).await;
    assert_eq!(parent_saw(&w, "r1"), "attachment not available");
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!(runs, 0, "no run row");
}

#[tokio::test]
async fn start_agent_with_a_foreign_handle_is_refused_and_spends_nothing() {
    let foreign = handle_of('b');
    let w = world(vec![calls(&[agent_call_with("s1", START, &[&foreign])]), text_turn("ok")], limits(3)).await;
    attach_to(&w.pool, "room-b", 'b', "secret.pdf").await;
    inbound(&w).await;
    assert_eq!(parent_saw(&w, "s1"), "attachment not available");
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!(runs, 0, "no agent_run row");
    let tasks: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE source = 'agent'").fetch_one(&w.pool).await.unwrap();
    assert_eq!(tasks, 0, "no task row");
}
