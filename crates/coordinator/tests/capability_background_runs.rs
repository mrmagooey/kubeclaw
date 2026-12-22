//! Capability-started background agent runs (docs/specs/2026-12-22-v2-capability-background-runs.md), at the coordinator level.
//!
//! This file owns the shared harness (`W`, `world`, `child`); later tasks append tests and extend `W` (the HTTP state of the gateway
//! tests is one more field, built by its own constructor, so the tests here are untouched by it).

mod common;

use common::{grant_both, rich_deps, running_task, task_world, RecordingSink};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::delivery::DeliveryOutcome;
use kubeclaw_coordinator::task::events::{deliver_pass, TaskEventDeps};
use kubeclaw_coordinator::task::{agent_pass, task_tick_and_wait};
use kubeclaw_coordinator::turn::agent::profile_snapshot;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{FakeCapability, HttpMcpClient};
use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile};
use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
use kubeclaw_store::conversation::ConversationId;
use kubeclaw_store::task::{self, CreateOutcome, NewTask, ParentLink, TaskId, TaskRow};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(30);

// ------------------------------------------------------------------------------------------------ the harness

/// alice, her conversation `c1` on `chan-1`, capability `echo` (`uses {"tasks":true,"agents":["general"]}`) with a RUNNING task
/// (`parent`), the profile `general`, and the grants a run needs (user and channel). `llm` answers every model request in order.
pub struct W {
    pub pool: PgPool,
    pub deps: Arc<TurnDeps>,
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
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true, "agents": ["general"]}), true).await;
    for resource in ["tool:kubeclaw/run_agent", "agent:general"] {
        grant_both(&pool, &t.principal, "chan-1", resource).await;
    }
    agent_profile::put(&pool, &general()).await.unwrap();
    let llm = Arc::new(FakeLlm::scripted(replies.into_iter().map(reply).collect()));
    let sink = Arc::new(RecordingSink::default());
    let deps = Arc::new(rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    ));
    let parent = running_task(&pool, t.principal, "c1", "parent-1").await;
    W {
        pool,
        deps,
        llm,
        sink,
        alice: t.principal,
        conv: t.conv,
        parent,
        _g: g,
    }
}

/// A child of `w.parent`: its task row (source `agent`, linked to the parent) and a PENDING `agent_run` started by capability `echo`.
/// `key` is the run's task text. Task 9 replaces this with the real start. Returns the run id (= the child task id).
pub async fn child(w: &W, key: &str) -> Uuid {
    let run_id = Uuid::new_v4();
    let external_id = task::agent_external_id(run_id);
    let outcome = task::create_task(
        &w.pool,
        &NewTask {
            chain_depth: 0,
            source: "agent",
            id: Some(run_id),
            global_cap: Some(100),
            capability: "general",
            external_id: &external_id,
            principal: w.alice,
            channel_instance: "chan-1",
            conversation_ref: "c1",
            conversation_id: w.conv.0,
            origin_turn_id: "turn-0",
            description: key,
            deadline_seconds: 600,
            refuse: None,
            origin_tool: None,
            parent: Some(ParentLink {
                id: w.parent.id,
                capability: "echo",
                max_children: 10,
                max_nested_calls: 100,
                min_remaining_secs: 30,
            }),
        },
    )
    .await
    .unwrap();
    let CreateOutcome::Created(row) = outcome else {
        panic!("child task: {outcome:?}")
    };
    let profile = general();
    let run = NewRun {
        id: Some(run_id),
        profile: profile.name.clone(),
        mode: "background".into(),
        principal: w.alice.0,
        conversation_id: w.conv.0,
        channel_instance_id: "chan-1".into(),
        conversation_ref: "c1".into(),
        parent_turn_id: "turn-0".into(),
        parent_tool_use_id: String::new(),
        task_id: Some(row.id.0),
        status: RunStatus::Pending,
        profile_snapshot: profile_snapshot(&profile),
        effective_tools: json!([]),
        model: None,
        task_text: key.into(),
        chain_depth: 0,
        attachments: vec![],
        started_by: StartedBy::Capability,
        started_via: Some("capability:echo".into()),
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
    };
    let owner = w.deps.background.instance_id();
    agent_run::insert(&w.pool, &run, owner, w.deps.background.agent_lease(), None)
        .await
        .unwrap();
    run_id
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
