//! Capability-started background agent runs (docs/specs/2026-12-22-v2-capability-background-runs.md), at the coordinator level.
//!
//! This file owns the shared harness (`W`, `world`, `child`, which starts a run through the real `start_background`); later tasks append tests and extend `W` (the HTTP state of the gateway
//! tests is one more field, built by its own constructor, so the tests here are untouched by it).

mod common;

use common::{grant_both, rich_deps, running_task, task_world, RecordingSink};
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::delivery::DeliveryOutcome;
use kubeclaw_coordinator::task::events::{deliver_pass, TaskEventDeps};
use kubeclaw_coordinator::task::{agent_pass, task_tick_and_wait};
use kubeclaw_coordinator::turn::agent::capability_bg::{
    capability_run_id, BackgroundRunOutcome, BackgroundRunRequest,
};
use kubeclaw_coordinator::turn::agent::launcher::{AgentLauncher, TurnAgentLauncher};
use kubeclaw_coordinator::turn::agent::profile_snapshot;
use kubeclaw_coordinator::turn::control::{AgentRunLimits, TurnControl};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{FakeCapability, HttpMcpClient};
use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile};
use kubeclaw_store::agent_run::{self, ChildRun, NewRun, RunStatus, StartedBy};
use kubeclaw_store::conversation::ConversationId;
use kubeclaw_store::task::{self, TaskId, TaskRow};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(30);
/// How long a start waits for its principal's start lock in these tests (production: 10 s).
const START_WAIT: Duration = Duration::from_millis(600);

// ------------------------------------------------------------------------------------------------ the harness

/// alice, her conversation `c1` on `chan-1`, capability `echo` (`uses {"tasks":true,"agents":["general"]}`) with a RUNNING task
/// (`parent`), the profile `general`, and the grants a run needs (user and channel). `llm` answers every model request in order.
pub struct W {
    pub pool: PgPool,
    pub deps: Arc<TurnDeps>,
    pub launcher: Arc<TurnAgentLauncher>,
    pub llm: Arc<FakeLlm>,
    pub sink: Arc<RecordingSink>,
    pub alice: PrincipalId,
    pub conv: ConversationId,
    pub parent: TaskRow,
    pub _g: kubeclaw_test_support::Guard,
}

fn reply(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}

fn general() -> AgentProfile {
    AgentProfile {
        name: "general".into(),
        description: "the general profile".into(),
        system_prompt: "Be brief.".into(),
        model: None,
        tools: vec!["*".into()],
        max_iterations: 10,
        max_output_tokens: None,
        timeout_seconds: 300,
        default_deadline_seconds: 3600,
        thinking_budget_tokens: None,
        modes: AgentMode::Both,
        updated_at: chrono::Utc::now(),
    }
}

/// `replies` model answers are scripted, in the order the requests arrive.
pub async fn world(replies: Vec<&str>) -> W {
    world_with(replies, None).await
}

/// [`world`] with the agent-run limits `limits` (the defaults when `None`).
pub async fn world_with(replies: Vec<&str>, limits: Option<AgentRunLimits>) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true, "agents": ["general"]}), true).await;
    for resource in ["tool:kubeclaw/run_agent", "agent:general"] {
        grant_both(&pool, &t.principal, "chan-1", resource).await;
    }
    agent_profile::put(&pool, &general()).await.unwrap();
    common::insert_tool(&pool, "plain").await;
    grant_both(&pool, &t.principal, "chan-1", "tool:plain").await;
    let llm = Arc::new(FakeLlm::scripted(replies.into_iter().map(reply).collect()));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    );
    deps.jobs = Arc::new(FakeJobRunner::new(HashMap::from([(
        "plain".to_string(),
        JobResult::Ok(json!({"content": [{"type": "text", "text": "ok"}], "isError": false})),
    )])));
    if let Some(limits) = limits {
        deps.turn_control =
            Arc::new(TurnControl::new(Duration::from_secs(60)).with_agent_run_limits(limits));
    }
    let deps = Arc::new(deps);
    let launcher = Arc::new(TurnAgentLauncher::new(deps.clone()).with_start_wait(START_WAIT));
    let parent = running_task(&pool, t.principal, "c1", "parent-1").await;
    W {
        pool,
        deps,
        launcher,
        llm,
        sink,
        alice: t.principal,
        conv: t.conv,
        parent,
        _g: g,
    }
}

/// The request every test starts from: alice's `echo` task, profile `general`, no key.
pub fn request(w: &W, task: &str) -> BackgroundRunRequest {
    BackgroundRunRequest {
        principal: w.alice,
        via: "capability:echo".into(),
        parent_task: w.parent.id,
        profile: "general".into(),
        task: task.into(),
        attachments: vec![],
        deadline_seconds: None,
        idempotency_key: None,
        ceiling: None,
        max_nested_calls: 100,
    }
}

/// Starts `request` through the launcher.
pub async fn start(w: &W, request: BackgroundRunRequest) -> BackgroundRunOutcome {
    tokio::time::timeout(WAIT, w.launcher.start_background(request))
        .await
        .expect("a start must not hang")
}

/// A child of `w.parent` started for real (`start_background`, no key); `task` is the run's task text. Returns the run id (= the child
/// task id).
pub async fn child(w: &W, task: &str) -> Uuid {
    match start(w, request(w, task)).await {
        BackgroundRunOutcome::Started(run) => run.run.row.id,
        other => panic!("the child did not start: {other:?}"),
    }
}

/// Runs every pending run to its end.
async fn run_pending(w: &W) {
    tokio::time::timeout(WAIT, agent_pass(&w.deps))
        .await
        .expect("the agent pass must not hang");
    tokio::time::timeout(WAIT, w.deps.background.wait_agents_idle())
        .await
        .expect("the runs drain");
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

// ------------------------------------------------------------------------------------------------ Task 8: delivery, notices

#[tokio::test]
async fn completed_child_is_undeliverable_caller() {
    let w = world(vec!["REPORT: done"]).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    let status: String = sqlx::query_scalar("SELECT status FROM task WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        status, "completed",
        "the child ran to its end through its run"
    );

    let denies = count(
        &w.pool,
        "SELECT count(*) FROM authz_audit WHERE verdict = 'deny'",
    )
    .await;
    let model_calls = w.llm.requests().len();
    let outcomes = tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps))
        .await
        .expect("a tick");
    assert_eq!(outcomes, vec![(TaskId(id), DeliveryOutcome::Caller)]);
    let (delivery, reason): (String, Option<String>) =
        sqlx::query_as("SELECT delivery_status, delivery_reason FROM task WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (delivery.as_str(), reason.as_deref()),
        ("undeliverable", Some("caller"))
    );
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM authz_audit WHERE verdict = 'deny'"
        )
        .await,
        denies,
        "no deny audit row"
    );
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM hook_notice").await,
        0,
        "no notice"
    );
    assert!(
        w.sink.starts().is_empty() && w.sink.ends().is_empty(),
        "nothing was sent to the channel"
    );
    assert_eq!(
        w.llm.requests().len(),
        model_calls,
        "no follow-up turn started"
    );
}

#[tokio::test]
async fn parent_still_gets_exactly_one_followup() {
    // Reply 0 is the child's run, reply 1 the parent's follow-up turn.
    let w = world(vec!["REPORT: done", "all done"]).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;
    let done = task::complete_task(
        &w.pool,
        "capability",
        "echo",
        "parent-1",
        &json!([{"type": "text", "text": "parent result"}]),
        false,
        task::ResultFiltered::None,
    )
    .await
    .unwrap();
    assert!(
        matches!(done, task::CompleteOutcome::Completed(_)),
        "{done:?}"
    );

    let outcomes = tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps))
        .await
        .expect("a tick");
    let of = |t: TaskId| {
        outcomes
            .iter()
            .filter(|(i, _)| *i == t)
            .map(|(_, o)| o.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(of(TaskId(id)), vec![DeliveryOutcome::Caller]);
    assert_eq!(
        of(w.parent.id),
        vec![DeliveryOutcome::Started],
        "{outcomes:?}"
    );
    assert_eq!(w.sink.starts().len(), 1, "exactly one follow-up turn");
    assert_eq!(
        w.llm.requests().len(),
        2,
        "the child's run and the parent's follow-up"
    );
    let delivery: String = sqlx::query_scalar("SELECT delivery_status FROM task WHERE id = $1")
        .bind(w.parent.id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(delivery, "delivered");
}

#[tokio::test]
async fn queue_notice_skips_a_child() {
    use wiremock::matchers::body_partial_json;
    let w = world(vec!["REPORT: done"]).await;
    let id = child(&w, "scan").await;
    run_pending(&w).await;

    // A capability declaring the hook whose reply carries a notice, granted to alice.
    let server = wiremock::MockServer::start().await;
    for (method, body) in [
        ("notifications/initialized", None),
        (
            "initialize",
            Some(json!({"protocolVersion": "2025-06-18", "capabilities": {}})),
        ),
        (
            "tools/call",
            Some(
                json!({"content": [{"type": "text", "text": "ok"}], "isError": false, "_meta": {"kubeclaw/notice": "child done"}}),
            ),
        ),
    ] {
        let mock = wiremock::Mock::given(body_partial_json(json!({"method": method})));
        match body {
            None => {
                mock.respond_with(wiremock::ResponseTemplate::new(202))
                    .mount(&server)
                    .await
            }
            Some(result) => mock.respond_with(EchoId(result)).mount(&server).await,
        }
    }
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ('notifier', $1, $2, '{}'::text[], ARRAY['kubeclaw.on_task_complete'])",
    )
    .bind(format!("registry.example/notifier@sha256:{}", "0".repeat(64)))
    .bind(server.uri())
    .execute(&w.pool)
    .await
    .unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", "capability:notifier").await;
    // The outbox never gets a row for a child; write one by hand, as a belt check.
    sqlx::query(
        "INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at) \
         SELECT gen_random_uuid(), t.id, t.principal, 'notifier', t.status, t.ended_at FROM task t WHERE t.id = $1",
    )
    .bind(id)
    .execute(&w.pool)
    .await
    .unwrap();

    let deps = TaskEventDeps {
        pool: w.pool.clone(),
        client: Arc::new(HttpMcpClient::new(Duration::from_secs(5))),
        keyring: Arc::new(kubeclaw_broker::KeyRing::generate("k1")),
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(w.pool.clone())),
        identity_token_max_bytes: 4096,
    };
    let report = deliver_pass(&deps).await.unwrap();
    assert_eq!(
        report.delivered, 1,
        "the hook call itself still happened: {report:?}"
    );
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM hook_notice").await,
        0,
        "but no notice was queued for the child"
    );
}

/// Answers with `body` as the result, carrying the REQUEST'S OWN id (the client rejects a canned id).
struct EchoId(serde_json::Value);
impl wiremock::Respond for EchoId {
    fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
        let id = serde_json::from_slice::<serde_json::Value>(&req.body)
            .map(|v| v["id"].clone())
            .unwrap_or_default();
        wiremock::ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": id, "result": self.0}))
    }
}

// ------------------------------------------------------------------------------------------------ Task 9: the start

fn started(outcome: BackgroundRunOutcome) -> Box<ChildRun> {
    match outcome {
        BackgroundRunOutcome::Started(run) => run,
        other => panic!("expected Started, got {other:?}"),
    }
}

async fn bucket(w: &W, kind: &str, tokens: i32) {
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES ($1, NULL, $2, $3, 5, 0, now())",
    )
    .bind(w.alice.0)
    .bind(kind)
    .bind(f64::from(tokens))
    .execute(&w.pool)
    .await
    .unwrap();
}

async fn agent_tasks(pool: &PgPool) -> i64 {
    count(pool, "SELECT count(*) FROM task WHERE source = 'agent'").await
}

async fn run_rows(pool: &PgPool) -> i64 {
    count(pool, "SELECT count(*) FROM agent_run").await
}

async fn parent_nested_calls(w: &W) -> i32 {
    task::get_task(&w.pool, w.parent.id)
        .await
        .unwrap()
        .unwrap()
        .nested_calls
}

#[tokio::test]
async fn start_creates_task_run_and_audit() {
    let w = world(vec![]).await;
    let before = parent_nested_calls(&w).await;
    let run = started(start(&w, request(&w, "scan")).await);
    let id = run.run.row.id;

    let t = task::get_task(&w.pool, TaskId(id)).await.unwrap().unwrap();
    assert_eq!(
        (t.source.as_str(), t.parent_task_id),
        ("agent", Some(w.parent.id.0))
    );
    assert_eq!(t.external_id, task::agent_external_id(id));
    assert_eq!(
        (
            t.channel_instance.as_str(),
            t.conversation_ref.as_str(),
            t.origin_turn_id.as_str()
        ),
        (
            w.parent.channel_instance.as_str(),
            w.parent.conversation_ref.as_str(),
            w.parent.origin_turn_id.as_str()
        )
    );
    assert_eq!(t.conversation_id, Some(w.conv.0));

    let r = agent_run::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(
        (
            r.started_by.as_str(),
            r.started_via.as_deref(),
            r.mode.as_str(),
            r.approval_reachable,
            r.status.as_str()
        ),
        (
            "capability",
            Some("capability:echo"),
            "background",
            false,
            "pending"
        )
    );
    assert_eq!(r.task_id, Some(id));
    assert_eq!(r.task_text, "scan");
    assert_eq!(r.parent_turn_id, w.parent.origin_turn_id);

    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT resource, verdict, via FROM authz_audit WHERE principal = $1 AND verb = 'invoke' ORDER BY id",
    )
    .bind(w.alice.0)
    .fetch_all(&w.pool)
    .await
    .unwrap();
    for resource in ["tool:kubeclaw/run_agent", "agent:general"] {
        assert!(
            rows.contains(&(
                resource.into(),
                "allow".into(),
                Some("capability:echo".into())
            )),
            "{resource}: {rows:?}"
        );
    }
    assert!(
        rows.contains(&(
            format!("task:{id}"),
            "allow".into(),
            Some("agent:general".into())
        )),
        "the task creation is audited with the task's own source label: {rows:?}"
    );
    tokio::time::timeout(Duration::from_secs(2), w.deps.background.wake_notified())
        .await
        .expect("the agent pass was woken");
    assert_eq!(parent_nested_calls(&w).await, before + 1);
}

#[tokio::test]
async fn denied_profile_is_audited_and_spends_nothing() {
    let w = world(vec![]).await;
    let before = parent_nested_calls(&w).await;
    let mut req = request(&w, "scan");
    req.profile = "other".into();
    let outcome = start(&w, req).await;
    assert!(
        matches!(
            &outcome,
            BackgroundRunOutcome::NotAvailable { audited: true, .. }
        ),
        "{outcome:?}"
    );
    let denies: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT resource, via FROM authz_audit WHERE principal = $1 AND verdict = 'deny'",
    )
    .bind(w.alice.0)
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        denies,
        vec![("agent:other".into(), Some("capability:echo".into()))]
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
    assert_eq!(parent_nested_calls(&w).await, before, "no budget spent");
    // The twin: the granted profile starts.
    started(start(&w, request(&w, "scan")).await);
}

#[tokio::test]
async fn idempotent_replay_returns_same_run() {
    let w = world(vec![]).await;
    let before = parent_nested_calls(&w).await;
    let mut req = request(&w, "scan");
    req.idempotency_key = Some("k".into());
    let first = started(start(&w, req.clone()).await);
    let BackgroundRunOutcome::Replayed(again) = start(&w, req.clone()).await else {
        panic!("the second start with the key must replay");
    };
    assert_eq!(first.run.row.id, again.run.row.id);
    assert_eq!(
        first.run.row.id,
        capability_run_id("echo", w.alice.0, w.parent.id.0, "k", "general")
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (1, 1)
    );
    assert_eq!(
        parent_nested_calls(&w).await,
        before + 1,
        "the replay spent no budget"
    );
}

#[tokio::test]
async fn different_key_principal_task_profile_give_different_runs() {
    let w = world(vec![]).await;
    let mut special = general();
    special.name = "special".into();
    agent_profile::put(&w.pool, &special).await.unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", "agent:special").await;
    let parent2 = running_task(&w.pool, w.alice, "c1", "parent-2").await;

    let keyed = |key: &str| {
        let mut r = request(&w, "scan");
        r.idempotency_key = Some(key.into());
        r
    };
    let mut other_profile = keyed("k");
    other_profile.profile = "special".into();
    let mut other_parent = keyed("k");
    other_parent.parent_task = parent2.id;
    let mut ids = std::collections::HashSet::new();
    for req in [keyed("k"), keyed("k2"), other_profile, other_parent] {
        ids.insert(started(start(&w, req).await).run.row.id);
    }
    assert_eq!(ids.len(), 4, "four distinct runs");
    assert_eq!(agent_tasks(&w.pool).await, 4);
}

#[tokio::test]
async fn burned_key_is_key_used() {
    let w = world(vec![]).await;
    let mut req = request(&w, "scan");
    req.idempotency_key = Some("k".into());
    let id = started(start(&w, req.clone()).await).run.row.id;
    sqlx::query("DELETE FROM agent_run WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    let outcome = start(&w, req).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::KeyUsed),
        "{outcome:?}"
    );
    let (status, by): (String, Option<String>) =
        sqlx::query_as("SELECT status, cancelled_by FROM task WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (status.as_str(), by.as_deref()),
        ("cancelled", Some("capability:echo")),
        "the orphan task of the burned key is cancelled, labelled with the capability"
    );
}

#[tokio::test]
async fn refused_start_does_not_burn_the_key() {
    let limits = AgentRunLimits {
        max_per_task: 1,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], Some(limits)).await;
    let first = started(start(&w, request(&w, "one")).await).run.row.id;
    let mut req = request(&w, "two");
    req.idempotency_key = Some("k".into());
    let outcome = start(&w, req.clone()).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::TooManyRuns),
        "{outcome:?}"
    );
    assert_eq!(
        agent_tasks(&w.pool).await,
        1,
        "the refusal wrote no task row"
    );
    task::cancel_task_system(&w.pool, TaskId(first), "test")
        .await
        .unwrap();
    started(start(&w, req).await);
}

#[tokio::test]
async fn concurrent_same_key_starts_yield_one_run() {
    let w = world(vec![]).await;
    let mut req = request(&w, "scan");
    req.idempotency_key = Some("k".into());
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let launcher = w.launcher.clone();
            let req = req.clone();
            tokio::spawn(async move { launcher.start_background(req).await })
        })
        .collect();
    let mut started_n = 0;
    for h in handles {
        match tokio::time::timeout(WAIT, h)
            .await
            .expect("no hang")
            .unwrap()
        {
            BackgroundRunOutcome::Started(_) => started_n += 1,
            BackgroundRunOutcome::Replayed(_) | BackgroundRunOutcome::RequestInProgress => {}
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(started_n, 1);
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (1, 1)
    );
}

#[tokio::test]
async fn start_lock_timeout_maps() {
    let w = world(vec![]).await;
    let kind = agent_run::StartLockKind::Capability;
    let held = agent_run::lock_start(
        &w.pool,
        &w.launcher.start_gate(),
        kind,
        w.alice.0,
        Duration::from_secs(1),
    )
    .await
    .unwrap()
    .expect("the lock is free");
    let outcome = start(&w, request(&w, "scan")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::RequestInProgress),
        "{outcome:?}"
    );
    held.unlock().await;
    started(start(&w, request(&w, "scan")).await);

    // Every start slot of the process is taken by another user's start.
    let w = world(vec![]).await;
    let launcher = Arc::new(
        TurnAgentLauncher::new(w.deps.clone())
            .with_start_permits(1)
            .with_start_wait(START_WAIT),
    );
    let bob = common::insert_user(&w.pool, "bob").await;
    let held = agent_run::lock_start(
        &w.pool,
        &launcher.start_gate(),
        kind,
        bob.0,
        Duration::from_secs(1),
    )
    .await
    .unwrap()
    .expect("the gate is free");
    let outcome = launcher.start_background(request(&w, "scan")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::StartBusy),
        "{outcome:?}"
    );
    held.unlock().await;
}

#[tokio::test]
async fn limits_and_caps() {
    // Per-task cap.
    let limits = AgentRunLimits {
        max_per_task: 1,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], Some(limits)).await;
    started(start(&w, request(&w, "one")).await);
    let outcome = start(&w, request(&w, "two")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::TooManyRuns),
        "{outcome:?}"
    );

    // The parent's nested-call budget: refused, and the count unchanged.
    let w = world(vec![]).await;
    sqlx::query("UPDATE task SET nested_calls = 100 WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let outcome = start(&w, request(&w, "scan")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::TaskBudget),
        "{outcome:?}"
    );
    assert_eq!(
        (parent_nested_calls(&w).await, agent_tasks(&w.pool).await),
        (100, 0)
    );

    // The user's 20 running tasks.
    let w = world(vec![]).await;
    for i in 0..20 {
        running_task(&w.pool, w.alice, "c1", &format!("filler-{i}")).await;
    }
    let BackgroundRunOutcome::Capacity(text) = start(&w, request(&w, "scan")).await else {
        panic!("expected Capacity");
    };
    assert_eq!(text, "too many running background tasks (limit 20)");

    // The global background cap.
    let limits = AgentRunLimits {
        max_background: 1,
        ..AgentRunLimits::default()
    };
    let w = world_with(vec![], Some(limits)).await;
    started(start(&w, request(&w, "one")).await);
    let BackgroundRunOutcome::Capacity(text) = start(&w, request(&w, "two")).await else {
        panic!("expected Capacity");
    };
    assert_eq!(text, "too many subagents are running; try later");

    // The parent's deadline: under 30 s left is refused; a longer request is clamped to the parent's.
    let w = world(vec![]).await;
    sqlx::query("UPDATE task SET deadline_at = now() + interval '20 seconds' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let outcome = start(&w, request(&w, "scan")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::DeadlineTooClose),
        "{outcome:?}"
    );
    sqlx::query("UPDATE task SET deadline_at = now() + interval '90 seconds' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let mut req = request(&w, "scan");
    req.deadline_seconds = Some(86_400);
    let id = started(start(&w, req).await).run.row.id;
    let parent = task::get_task(&w.pool, w.parent.id).await.unwrap().unwrap();
    let child = task::get_task(&w.pool, TaskId(id)).await.unwrap().unwrap();
    assert!(
        child.deadline_at <= parent.deadline_at,
        "{} > {}",
        child.deadline_at,
        parent.deadline_at
    );
}

async fn tokens(w: &W, kind: &str) -> f64 {
    sqlx::query_scalar("SELECT tokens::float8 FROM quota_bucket WHERE kind = $1")
        .bind(kind)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn quota_refusal_keeps_the_token() {
    // agent_run exhausted: refused, task_create untouched, nothing written.
    let w = world(vec![]).await;
    bucket(&w, "agent_run", 0).await;
    bucket(&w, "task_create", 5).await;
    let outcome = start(&w, request(&w, "scan")).await;
    let BackgroundRunOutcome::Quota(text) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(text.contains("quota exceeded for agent_run"), "{text}");
    assert_eq!(tokens(&w, "task_create").await, 5.0);
    assert_eq!(agent_tasks(&w.pool).await, 0);

    // task_create exhausted: refused, and the agent_run token stays spent.
    let w = world(vec![]).await;
    bucket(&w, "agent_run", 5).await;
    bucket(&w, "task_create", 0).await;
    let outcome = start(&w, request(&w, "scan")).await;
    let BackgroundRunOutcome::Quota(text) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(text.contains("quota exceeded for task_create"), "{text}");
    assert_eq!(tokens(&w, "agent_run").await, 4.0);
    assert_eq!(agent_tasks(&w.pool).await, 0);
}

#[tokio::test]
async fn ceiling_narrows_stored_effective_tools() {
    let w = world(vec![]).await;
    let open = started(start(&w, request(&w, "one")).await);
    assert!(
        open.run.row.effective_tools.to_string().contains("plain"),
        "{}",
        open.run.row.effective_tools
    );
    let mut req = request(&w, "two");
    req.ceiling = Some(vec!["other_tool".into()]);
    let narrowed = started(start(&w, req).await);
    assert!(
        !narrowed
            .run
            .row
            .effective_tools
            .to_string()
            .contains("plain"),
        "{}",
        narrowed.run.row.effective_tools
    );
}

#[tokio::test]
async fn attachments_resolve_in_the_parents_conversation() {
    let w = world(vec![]).await;
    grant_both(&w.pool, &w.alice, "chan-1", "tool:kubeclaw/read_attachment").await;
    let sha = "a".repeat(64);
    let png: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
    kubeclaw_store::attachment::insert_blob(
        &w.pool,
        "chan-1",
        &sha,
        "image/png",
        png.len() as i64,
        png,
    )
    .await
    .unwrap();
    let blocks = json!([{"type": "kubeclaw_attachment", "sha256": sha, "mime": "image/png", "size": png.len(), "name": "pic.png"}]);
    kubeclaw_store::conversation::append_user_message_with_attachments(
        &w.pool,
        w.conv,
        &blocks,
        "chan-1",
        &[sha],
        None,
    )
    .await
    .unwrap();
    let mut req = request(&w, "look");
    req.attachments = vec!["att_aaaaaaaaaaaa".into()];
    let run = started(start(&w, req).await);
    assert_eq!(
        run.run.row.attachments.as_array().map(Vec::len),
        Some(1),
        "{}",
        run.run.row.attachments
    );

    let mut unknown = request(&w, "look");
    unknown.attachments = vec!["att_bbbbbbbbbbbb".into()];
    let outcome = start(&w, unknown).await;
    assert!(
        matches!(
            &outcome,
            BackgroundRunOutcome::NotAvailable { audited: false, .. }
        ),
        "{outcome:?}"
    );
    assert_eq!(agent_tasks(&w.pool).await, 1);
}

#[tokio::test]
async fn parent_gone_between_read_and_create() {
    let w = world(vec![]).await;
    // Hold the parent's row: the start reads it (a plain read), then waits for the lock in the create transaction.
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM task WHERE id = $1 FOR UPDATE")
        .bind(w.parent.id.0)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let launcher = w.launcher.clone();
    let req = request(&w, "scan");
    let racing = tokio::spawn(async move { launcher.start_background(req).await });
    tokio::time::sleep(Duration::from_millis(400)).await;
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let outcome = tokio::time::timeout(WAIT, racing)
        .await
        .expect("no hang")
        .unwrap();
    assert!(
        matches!(outcome, BackgroundRunOutcome::ParentNotRunning),
        "{outcome:?}"
    );
    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0),
        "no orphan"
    );
}

#[tokio::test]
async fn insert_failure_cancels_the_task() {
    let w = world(vec![]).await;
    let mut req = request(&w, "scan");
    req.idempotency_key = Some("k".into());
    let run_id = capability_run_id("echo", w.alice.0, w.parent.id.0, "k", "general");
    // An `agent_run` row (a running foreground one: a pending row needs a task) with the run's id: the start's own insert then fails on the primary key.
    let profile = general();
    let squatter = NewRun {
        id: Some(run_id),
        profile: profile.name.clone(),
        mode: "foreground".into(),
        principal: w.alice.0,
        conversation_id: w.conv.0,
        channel_instance_id: "chan-1".into(),
        conversation_ref: "c1".into(),
        parent_turn_id: "turn-0".into(),
        parent_tool_use_id: String::new(),
        task_id: None,
        status: RunStatus::Running,
        profile_snapshot: profile_snapshot(&profile),
        effective_tools: json!([]),
        model: None,
        task_text: "squat".into(),
        chain_depth: 0,
        attachments: vec![],
        started_by: StartedBy::Capability,
        started_via: Some("capability:echo".into()),
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
    };
    agent_run::insert(
        &w.pool,
        &squatter,
        w.deps.background.instance_id(),
        w.deps.background.agent_lease(),
        None,
    )
    .await
    .unwrap();
    let outcome = start(&w, req).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::Internal),
        "{outcome:?}"
    );
    let (status, by): (String, Option<String>) =
        sqlx::query_as("SELECT status, cancelled_by FROM task WHERE id = $1")
            .bind(run_id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (status.as_str(), by.as_deref()),
        ("cancelled", Some("system:agent_start_failed"))
    );
}

#[tokio::test]
async fn parent_of_another_user_or_without_conversation_is_not_running() {
    let w = world(vec![]).await;
    let before = parent_nested_calls(&w).await;
    bucket(&w, "agent_run", 5).await;
    bucket(&w, "task_create", 5).await;

    // Another user against alice's parent: refused, nothing written or spent.
    let bob = common::insert_user(&w.pool, "bob").await;
    let mut req = request(&w, "scan");
    req.principal = bob;
    let outcome = start(&w, req).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::ParentNotRunning),
        "{outcome:?}"
    );

    // A parent whose conversation is gone (NULL): refused.
    sqlx::query("UPDATE task SET conversation_id = NULL WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let outcome = start(&w, request(&w, "scan")).await;
    assert!(
        matches!(outcome, BackgroundRunOutcome::ParentNotRunning),
        "{outcome:?}"
    );

    assert_eq!(
        (agent_tasks(&w.pool).await, run_rows(&w.pool).await),
        (0, 0)
    );
    assert_eq!(parent_nested_calls(&w).await, before);
    assert_eq!(
        (
            tokens(&w, "agent_run").await,
            tokens(&w, "task_create").await
        ),
        (5.0, 5.0)
    );
}
