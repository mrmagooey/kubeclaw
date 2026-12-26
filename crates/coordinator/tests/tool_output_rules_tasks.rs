//! Tool output rules at every task-result writer and at delivery (docs/specs/2026-11-29-v2-tool-output-rules.md 8.2-8.5, 9.3): a
//! capability completion over the gateway, a Job finish, a background subagent finish inside its transaction, the capability
//! launcher's preview, the sweep, and the two texts delivery creates itself (the spill preview and a guard replacement). Real
//! Postgres. Counters are asserted through the handle's own per-rule hits (the Prometheus counters are process-wide).
mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use common::*;
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::output_rules::{OutputRules, WITHHELD};
use kubeclaw_coordinator::task::background::{self, BackgroundJobs};
use kubeclaw_coordinator::task::background_text::OUTPUT_RESULT_TEXT;
use kubeclaw_coordinator::task::delivery::DeliveryOutcome;
use kubeclaw_coordinator::task::store_result::Writer;
use kubeclaw_coordinator::task::{agent_pass, task_tick_and_wait};
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::{run_turn, CallResult, FakeCapability, TurnDeps};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::agent_run::{self, NewRun, RunCounts, RunStatus, StartedBy};
use kubeclaw_store::task::{self, DeliveryStatus, ResultFiltered, TaskRow, TaskStatus};
use kubeclaw_store::task_output::{self as out, FinishOutcome};
use kubeclaw_store::tool_output_rule::{Matcher, ToolOutputRule};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const SECRET: &str = "sk-live-abc123def456";
const MARKER: &str = "[redacted: Key]";
const HANG: Duration = Duration::from_secs(60);
const RES: &str = "kubeclaw.on_tool_result";
const START: &str = "kubeclaw/start_agent";
const RUN: &str = "kubeclaw/run_agent";

// ------------------------------------------------------------------------------------------------ rules

fn rule(name: &str, kind: &str, value: &str, action: &str, tools: &[&str], label: Option<&str>) -> ToolOutputRule {
    ToolOutputRule {
        name: name.to_string(),
        matcher: Matcher { kind: kind.to_string(), value: value.to_string() },
        action: action.to_string(),
        tools: tools.iter().map(|t| t.to_string()).collect(),
        label: label.map(str::to_string),
        rich: "keep".to_string(),
        enabled: true,
        apply_to_nested: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn key_rule(tools: &[&str]) -> ToolOutputRule {
    rule("key", "regex", "sk-live-[a-z0-9]+", "redact", tools, Some("Key"))
}

fn rules_of(rows: Vec<ToolOutputRule>) -> Arc<OutputRules> {
    let rules = OutputRules::empty();
    rules.install_rows(rows);
    rules
}

fn hits(rules: &OutputRules, name: &str) -> u64 {
    rules.rule_hits().get(name).copied().unwrap_or(0)
}

/// A capability that subscribes to task completions with their result text, so the completion writes an outbox event.
async fn outbox_subscriber(pool: &PgPool) {
    seed_capability(pool, "watcher", "http://watcher.test/mcp", &["kubeclaw.on_task_complete"]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'watcher'")
        .bind(json!({"kubeclaw.on_task_complete": {"include_result": true}}))
        .execute(pool)
        .await
        .unwrap();
}

/// `(resource, verdict, reason, agent_run_id)` of every audit row the rules wrote, in order.
async fn audit_rows(pool: &PgPool) -> Vec<(String, String, String, Option<Uuid>)> {
    sqlx::query_as("SELECT resource, verdict, reason, agent_run_id FROM authz_audit WHERE via = 'tool_output_rules' ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

fn text_of_content(content: &Value) -> String {
    content.as_array().unwrap().iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n")
}

/// `(status, result_is_error, result text, result_preview, result_filtered, outbox result_text)` of a task.
async fn stored(pool: &PgPool, id: Uuid) -> (String, bool, String, String, String, Option<String>) {
    let (status, is_error, content, preview, filtered): (String, Option<bool>, Value, Option<String>, String) =
        sqlx::query_as("SELECT status, result_is_error, result_content, result_preview, result_filtered FROM task WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    let outbox: Option<String> = sqlx::query_scalar("SELECT result_text FROM task_event_outbox WHERE task_id = $1 ORDER BY id DESC LIMIT 1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap()
        .flatten();
    (status, is_error.unwrap_or(false), text_of_content(&content), preview.unwrap_or_default(), filtered, outbox)
}

fn assert_filtered_row(row: &(String, bool, String, String, String, Option<String>), what: &str) {
    for (field, text) in [("content", &row.2), ("preview", &row.3), ("outbox", row.5.as_ref().expect("an outbox event"))] {
        assert!(text.contains(MARKER) && !text.contains(SECRET), "{what} {field}: {text}");
    }
    assert_eq!(row.4, "redacted", "{what}: the flag is written with the content");
}

// ------------------------------------------------------------------------------------------------ the gateway (capability completion)

struct Gw {
    addr: std::net::SocketAddr,
    pool: PgPool,
    user: PrincipalId,
    token: String,
    _g: kubeclaw_test_support::Guard,
}

async fn gw_world(rules: Option<Arc<OutputRules>>) -> Gw {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        Arc::new(LiveTurns::default()),
        GatewayConfig::from_lookup(|_| None).unwrap().with_default_model("m"),
        "http://127.0.0.1:1",
    )
    .unwrap();
    let state = Arc::new(state);
    if let Some(r) = rules {
        state.set_output_rules(r);
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    insert_channel(&pool, "chan").await;
    outbox_subscriber(&pool).await;
    let user = insert_user(&pool, "u").await;
    let svc: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, kind, status) VALUES ('svc:echo', 'service', 'active') RETURNING id"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('echo', $1, 'http://echo:8080/mcp', '{}', '{}', $2)")
        .bind(format!("registry.example/echo@sha256:{}", "0".repeat(64)))
        .bind(json!({"tasks": true}))
        .execute(&pool)
        .await
        .unwrap();
    kubeclaw_store::conversation::load_or_create_conversation(&pool, "chan", "conv").await.unwrap();
    let token = ring
        .mint_delegation(
            &DelegationClaims { tree: None, cid: None,
                agent_run: None,
                guard_hops: None,
                sub: svc.to_string(),
                via: "capability:echo".to_string(),
                mode: DelegationMode::Service,
                turn_id: None,
                channel_instance: None,
                conversation_ref: None,
                depth: 1,
                epoch: Some(0),
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    Gw { addr, pool, user, token, _g: g }
}

/// A running capability task of `echo` whose origin tool is `origin` (the gateway completion reads it back).
async fn cap_task(gw: &Gw, ext: &str, origin: Option<&str>) -> TaskRow {
    use kubeclaw_store::task::{create_task, CreateOutcome, NewTask};
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&gw.pool, "chan", "conv").await.unwrap();
    match create_task(
        &gw.pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability: "echo",
            external_id: ext,
            principal: gw.user,
            channel_instance: "chan",
            conversation_ref: "conv",
            conversation_id: conv.0,
            origin_turn_id: "turn-0",
            description: &format!("task {ext}"),
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: origin,
            parent: None,
        },
    )
    .await
    .unwrap()
    {
        CreateOutcome::Created(r) => r,
        other => panic!("{other:?}"),
    }
}

async fn gw_complete(gw: &Gw, ext: &str, text: &str) -> u16 {
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/tasks/{ext}/complete", gw.addr))
        .header("content-type", "application/json")
        .header("x-kubeclaw-delegation", &gw.token)
        .body(json!({"content": [{"type": "text", "text": text}], "isError": false}).to_string())
        .send()
        .await
        .unwrap();
    resp.status().as_u16()
}

// ------------------------------------------------------------------------------------------------ the delivery world

struct D {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    deps: Arc<TurnDeps>,
    llm: Arc<FakeLlm>,
    sink: Arc<RecordingSink>,
    rules: Arc<OutputRules>,
}

fn replies(n: usize) -> Vec<Vec<StreamEvent>> {
    (0..n)
        .map(|i| vec![StreamEvent::TextDelta(format!("reply {i}")), StreamEvent::End { stop_reason: "end_turn".into() }])
        .collect()
}

fn deps_for(pool: &PgPool, llm: Arc<FakeLlm>, sink: Arc<RecordingSink>, cap: Arc<FakeCapability>, rules: &Arc<OutputRules>) -> Arc<TurnDeps> {
    let mut deps = rich_deps(pool.clone(), llm, cap, sink);
    deps.background = Arc::new(BackgroundJobs::new(BackgroundConfig::default()).with_output_rules(rules.clone()));
    deps.turn_control = Arc::new(TurnControl::default().with_output_rules(rules.clone()));
    Arc::new(deps)
}

async fn d_world(n: usize, rows: Vec<ToolOutputRule>) -> D {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    insert_background_tool(&pool, "slow", 3600, json!({})).await;
    grant_both(&pool, &t.principal, "chan-1", "tool:slow").await;
    outbox_subscriber(&pool).await;
    let llm = Arc::new(FakeLlm::scripted(replies(n)));
    let sink = Arc::new(RecordingSink::default());
    let rules = rules_of(rows);
    let deps = deps_for(&pool, llm.clone(), sink.clone(), Arc::new(FakeCapability::new(vec![], HashMap::new())), &rules);
    D { pool, _g: g, principal: t.principal, deps, llm, sink, rules }
}

fn ok_json(text: &str) -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": text}], "isError": false}))
}

/// A running Job row of `slow` that has uploaded and finished `bytes`.
async fn job_with_output(d: &D, bytes: &[u8]) -> TaskRow {
    let row = create_job_row(&d.pool, d.principal, "chan-1", "c1", "slow", None).await;
    out::stage_chunk(&d.pool, row.id, 0, bytes, 64 * 1024 * 1024).await.unwrap();
    assert!(matches!(out::finish_output(&d.pool, row.id).await.unwrap(), FinishOutcome::Finished { .. }));
    row
}

async fn tick(d: &D) -> Vec<(task::TaskId, DeliveryOutcome)> {
    tokio::time::timeout(HANG, task_tick_and_wait(&d.deps)).await.expect("a tick must not hang")
}

fn model_text(d: &D, row: &TaskRow) -> String {
    result_text(&d.llm.requests()[0], &format!("toolu_task_{}", row.id.0.simple()))
}

// ------------------------------------------------------------------------------------------------ writers

#[tokio::test]
async fn every_task_writer_is_filtered() {
    // (1) a capability's completion over the gateway; the rule is scoped to the qualified origin tool.
    let rules = rules_of(vec![key_rule(&["*"])]);
    let gw = gw_world(Some(rules.clone())).await;
    let t = cap_task(&gw, "scan-1", Some("scan")).await;
    assert_eq!(gw_complete(&gw, "scan-1", &format!("found {SECRET}")).await, 202);
    assert_filtered_row(&stored(&gw.pool, t.id.0).await, "capability");
    assert_eq!(hits(&rules, "key"), 1);

    // (2) a Job's completion through `finish_with_rules`.
    let d = d_world(1, vec![key_rule(&["*"])]).await;
    let job = create_job_row(&d.pool, d.principal, "chan-1", "c1", "slow", None).await;
    assert!(background::finish_with_rules(&d.pool, &d.rules, &job, ok_json(&format!("found {SECRET}")), &[]).await);
    assert_filtered_row(&stored(&d.pool, job.id.0).await, "job");
    let admin_row = task::get_task(&d.pool, job.id).await.unwrap().unwrap();
    assert_eq!(admin_row.result_filtered, ResultFiltered::Redacted);

    // The admin view and list show `result_filtered`.
    kubeclaw_store::seed_admin(&d.pool, "root", "pw-root-admin-1").await.unwrap();
    let addr = spawn_admin_server(d.pool.clone()).await;
    let token = http_login(addr, "root", "pw-root-admin-1").await;
    let c = reqwest::Client::new();
    let one: Value = c.get(format!("http://{addr}/admin/tasks/{}", job.id.0)).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(one["result_filtered"], "redacted", "{one}");
    let list: Value = c.get(format!("http://{addr}/admin/tasks")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    let listed = list["items"].as_array().or_else(|| list["tasks"].as_array()).expect("a list page");
    assert!(listed.iter().any(|t| t["id"] == job.id.0.to_string() && t["result_filtered"] == "redacted"), "{list}");
}

#[tokio::test]
async fn capability_task_uses_origin_tool_name() {
    let rules = rules_of(vec![key_rule(&["echo__scan"])]);
    let gw = gw_world(Some(rules.clone())).await;
    let scoped = cap_task(&gw, "scoped", Some("scan")).await;
    let other = cap_task(&gw, "other", Some("other")).await;
    let none = cap_task(&gw, "none", None).await;
    for ext in ["scoped", "other", "none"] {
        assert_eq!(gw_complete(&gw, ext, &format!("found {SECRET}")).await, 202);
    }
    assert_eq!(stored(&gw.pool, scoped.id.0).await.4, "redacted", "<cap>__<tool> matches the scoped rule");
    assert_eq!(stored(&gw.pool, other.id.0).await.4, "none");
    assert_eq!(stored(&gw.pool, none.id.0).await.4, "none", "a NULL origin tool is filtered only by `*`");
    assert!(stored(&gw.pool, none.id.0).await.2.contains(SECRET));
    // A `*` rule does filter the row without an origin tool.
    let rules = rules_of(vec![key_rule(&["*"])]);
    let gw = gw_world(Some(rules)).await;
    let none = cap_task(&gw, "none", None).await;
    assert_eq!(gw_complete(&gw, "none", &format!("found {SECRET}")).await, 202);
    assert_eq!(stored(&gw.pool, none.id.0).await.4, "redacted");
}

/// A gateway that was never given the rules handle fails closed: the completion is stored as the fixed withheld text.
#[tokio::test]
async fn unwired_gateway_withholds_every_completion() {
    let gw = gw_world(None).await;
    let t = cap_task(&gw, "scan-1", Some("scan")).await;
    assert_eq!(gw_complete(&gw, "scan-1", "harmless words").await, 202);
    let s = stored(&gw.pool, t.id.0).await;
    assert_eq!((s.2.as_str(), s.4.as_str()), (WITHHELD, "withheld"), "{s:?}");
}

#[tokio::test]
#[should_panic(expected = "already set")]
async fn a_second_set_output_rules_panics() {
    let pool = PgPool::connect_lazy("postgres://u:p@127.0.0.1:1/x").unwrap();
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool)),
        Some(KeyRing::generate("k1")),
        Arc::new(LiveTurns::default()),
        GatewayConfig::from_lookup(|_| None).unwrap().with_default_model("m"),
        "http://127.0.0.1:1",
    )
    .unwrap();
    state.set_output_rules(OutputRules::empty());
    state.set_output_rules(OutputRules::empty());
}

#[tokio::test]
async fn withhold_ignores_output_replacement() {
    let d = d_world(1, vec![rule("block", "literal", "too large", "withhold", &["slow"], None)]).await;
    let row = job_with_output(&d, b"the finished output").await;
    let result = JobResult::Error { exit_code: 0, stderr_tail: "tool output too large".into() };
    assert!(background::finish_with_rules(&d.pool, &d.rules, &row, result, &[]).await);
    let s = stored(&d.pool, row.id.0).await;
    assert_eq!((s.0.as_str(), s.1, s.2.as_str(), s.4.as_str()), ("failed", true, WITHHELD, "withheld"), "{s:?}");
    assert_ne!(s.2, OUTPUT_RESULT_TEXT, "the replacement would have reintroduced text");
    // Twin: no rule, the same inputs complete with the replacement text.
    let d = d_world(1, vec![]).await;
    let row = job_with_output(&d, b"the finished output").await;
    let result = JobResult::Error { exit_code: 0, stderr_tail: "tool output too large".into() };
    assert!(background::finish_with_rules(&d.pool, &d.rules, &row, result, &[]).await);
    let s = stored(&d.pool, row.id.0).await;
    assert_eq!((s.0.as_str(), s.1, s.2.as_str()), ("completed", false, OUTPUT_RESULT_TEXT), "{s:?}");
}

#[tokio::test]
async fn tool_of_failure_stores_nothing() {
    let gw = gw_world(None).await;
    let t = cap_task(&gw, "scan-1", Some("scan")).await;
    let watcher = PgPool::connect_with((*gw.pool.connect_options()).clone()).await.unwrap();
    let dead = PgPool::connect_with((*gw.pool.connect_options()).clone()).await.unwrap();
    dead.close().await;
    assert!(Writer::capability(&dead, "echo", "scan-1").await.is_err(), "an unreadable origin tool fails the completion");
    let (status,): (String,) = sqlx::query_as("SELECT status FROM task WHERE id = $1").bind(t.id.0).fetch_one(&watcher).await.unwrap();
    assert_eq!(status, "running");
}

#[tokio::test]
async fn metrics_render_has_the_counters() {
    let text = kubeclaw_coordinator::metrics::render_all();
    for family in ["kubeclaw_tool_output_rule_hits_total", "kubeclaw_tool_output_scan_overruns_total", "kubeclaw_tool_output_rule_build_errors_total"] {
        assert!(text.contains(&format!("# TYPE {family} counter")), "{family}: {text}");
    }
    assert!(!text.contains("rule=\""), "no rule name is ever a label");
}

// ------------------------------------------------------------------------------------------------ the agent writers

/// A background-agent world: alice may start the `general` profile; the scripted model starts a run, reports `report`, then answers.
struct A {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    principal: PrincipalId,
    rules: Arc<OutputRules>,
}

async fn a_world(rows: Vec<ToolOutputRule>, report: &str) -> A {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, "chan-a").await;
    outbox_subscriber(&pool).await;
    grant_both(&pool, &principal, "chan-a", &format!("tool:{START}")).await;
    grant_both(&pool, &principal, "chan-a", "agent:general").await;
    let script = vec![
        tool_call("c1", START, json!({"profile": "general", "task": "look"})),
        vec![StreamEvent::TextDelta("started".into()), StreamEvent::End { stop_reason: "end_turn".into() }],
        vec![StreamEvent::TextDelta(report.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }],
    ];
    let rules = rules_of(rows);
    let mut deps = rich_deps(pool.clone(), Arc::new(FakeLlm::scripted(script)), Arc::new(FakeCapability::new(vec![], HashMap::new())), Arc::new(RecordingSink::default()));
    deps.jobs = Arc::new(FakeJobRunner::new(HashMap::new()));
    deps.background = Arc::new(BackgroundJobs::new(BackgroundConfig { agent_run_max_resumes: 0, ..Default::default() }));
    deps.turn_control = Arc::new(TurnControl::default().with_output_rules(rules.clone()));
    A { pool, _g: g, deps: Arc::new(deps), principal, rules }
}

/// The parent starts the run, the agent pass claims it and the run finishes. Returns the agent task.
async fn run_background_agent(a: &A) -> TaskRow {
    let ctx = turn_ctx(&a.pool, a.principal, "chan-a", "thread-1").await;
    tokio::time::timeout(HANG, run_turn(&a.deps, ctx, Some("go".into()), vec![])).await.unwrap().unwrap();
    tokio::time::timeout(HANG, agent_pass(&a.deps)).await.unwrap();
    tokio::time::timeout(HANG, a.deps.background.wait_agents_idle()).await.expect("the background run drains");
    let id: Uuid = sqlx::query_scalar("SELECT id FROM task WHERE source = 'agent'").fetch_one(&a.pool).await.unwrap();
    task::get_task(&a.pool, task::TaskId(id)).await.unwrap().unwrap()
}

#[tokio::test]
async fn background_agent_finish_is_filtered_inside_the_transaction() {
    let a = a_world(vec![key_rule(&["*"])], &format!("the key is {SECRET}")).await;
    let t = run_background_agent(&a).await;
    assert_eq!(t.status, TaskStatus::Completed);
    let s = stored(&a.pool, t.id.0).await;
    assert_filtered_row(&s, "agent");
    assert_eq!(hits(&a.rules, "key"), 1);
    let rows = audit_rows(&a.pool).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0].0.as_str(), rows[0].1.as_str()), ("tool_output_rule:key", "allow"));
    assert_eq!(rows[0].2, format!("redact: {START} (task:{})", t.id.0));
}

#[tokio::test]
async fn agent_retry_does_not_rescan() {
    let a = a_world(vec![key_rule(&["*"])], &format!("the key is {SECRET}")).await;
    // The first transaction attempt that completes the task fails once (a sequence is not rolled back with the transaction).
    for stmt in [
        "CREATE SEQUENCE fail_once_seq",
        "CREATE FUNCTION fail_once() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF nextval('fail_once_seq') = 1 THEN RAISE EXCEPTION 'forced failure'; END IF; RETURN NEW; END $$",
        "CREATE TRIGGER fail_once BEFORE UPDATE ON task FOR EACH ROW WHEN (OLD.status = 'running' AND NEW.status = 'completed') EXECUTE FUNCTION fail_once()",
    ] {
        sqlx::query(stmt).execute(&a.pool).await.unwrap();
    }
    a.deps.background.set_agent_backoffs(vec![Duration::from_millis(10), Duration::from_millis(10)]);
    let t = run_background_agent(&a).await;
    assert_eq!(t.status, TaskStatus::Completed, "the retry completed the task");
    let used: i64 = sqlx::query_scalar("SELECT last_value FROM fail_once_seq").fetch_one(&a.pool).await.unwrap();
    assert!(used >= 2, "positive control: the first attempt really failed ({used})");
    assert_eq!(hits(&a.rules, "key"), 1, "one scan, however many attempts");
    assert_eq!(audit_rows(&a.pool).await.len(), 1, "one audit row set");
    assert_filtered_row(&stored(&a.pool, t.id.0).await, "agent after a retry");
}

/// A running agent task and its ended run row: the state the sweep completes.
async fn ended_run_with_open_task(pool: &PgPool, principal: PrincipalId, name: &str) -> (Uuid, Uuid) {
    let conv = turn_ctx(pool, principal, "chan-a", name).await.conversation.0;
    let run = Uuid::new_v4();
    let ext = task::agent_external_id(run);
    let task::CreateOutcome::Created(created) = task::create_task(
        pool,
        &task::NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "agent",
            id: Some(run),
            global_cap: Some(50),
            capability: "general",
            external_id: &ext,
            principal,
            channel_instance: "chan-a",
            conversation_ref: name,
            conversation_id: conv,
            origin_turn_id: "t0",
            description: "subagent general: old",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: Some(START),
            parent: None,
        },
    )
    .await
    .unwrap() else {
        panic!("not created")
    };
    let owner = Uuid::new_v4();
    agent_run::insert(
        pool,
        &NewRun {
            chain_depth: 0,
            started_by: StartedBy::Model,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
            attachments: vec![],
            id: Some(run),
            profile: "general".into(),
            mode: "background".into(),
            principal: principal.0,
            conversation_id: conv,
            channel_instance_id: "chan-a".into(),
            conversation_ref: name.into(),
            parent_turn_id: "t0".into(),
            parent_tool_use_id: "old".into(),
            task_id: Some(created.id.0),
            status: RunStatus::Running,
            profile_snapshot: json!({}),
            effective_tools: json!([]),
            model: None,
            task_text: "old".into(),
        },
        owner,
        Duration::from_secs(60), None,
    )
    .await
    .unwrap();
    assert!(agent_run::finish_pooled(pool, run, owner, 0, RunStatus::Completed, &RunCounts::default(), "done").await.unwrap());
    sqlx::query("UPDATE agent_run SET ended_at = now() - interval '120 seconds' WHERE id = $1").bind(run).execute(pool).await.unwrap();
    (run, created.id.0)
}

#[tokio::test]
async fn sweep_and_recovery_completions_are_prefiltered_and_unchanged() {
    // A rule that would match the fixed core text if it were scanned.
    let a = a_world(vec![rule("any", "regex", ".+", "withhold", &["*"], None)], "x").await;
    let (_, task_id) = ended_run_with_open_task(&a.pool, a.principal, "swept").await;
    tokio::time::timeout(HANG, agent_pass(&a.deps)).await.unwrap();
    let s = stored(&a.pool, task_id).await;
    assert_eq!((s.0.as_str(), s.1, s.4.as_str()), ("failed", true, "none"), "{s:?}");
    assert!(s.2.contains(kubeclaw_coordinator::task::agent::RESULT_LOST_TEXT), "the fixed text is stored as it is: {}", s.2);
    assert_eq!(hits(&a.rules, "any"), 0, "a prefiltered write counts nothing");
    assert_eq!(a.rules.scan_counts(), (0, 0, 0), "and scans nothing");
    assert!(audit_rows(&a.pool).await.is_empty());
}

// ------------------------------------------------------------------------------------------------ the launcher preview

#[tokio::test]
async fn launcher_preview_is_filtered() {
    use kubeclaw_coordinator::turn::agent::launcher::{AgentLauncher, AgentRunOutcome, AgentRunRequest, TurnAgentLauncher};
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, "chan-a").await;
    for res in ["tool:kubeclaw/run_agent", "agent:general"] {
        grant_both(&pool, &principal, "chan-a", res).await;
    }
    let rules = rules_of(vec![key_rule(&[RUN])]);
    let llm = Arc::new(FakeLlm::scripted(vec![vec![
        StreamEvent::TextDelta(format!("REPORT {SECRET}")),
        StreamEvent::End { stop_reason: "end_turn".into() },
    ]]));
    let mut deps = rich_deps(pool.clone(), llm, Arc::new(FakeCapability::new(vec![], HashMap::<String, CallResult>::new())), Arc::new(RecordingSink::default()));
    deps.jobs = Arc::new(FakeJobRunner::new(HashMap::new()));
    deps.turn_control = Arc::new(TurnControl::new(Duration::from_secs(60)).with_output_rules(rules.clone()));
    let deps = Arc::new(deps);
    let ctx = turn_ctx(&pool, principal, "chan-a", "thread-1").await;
    let _live = deps.live_turns.register(&ctx.turn_id.0, ctx.principal, 0, 4).unwrap();
    let launcher = TurnAgentLauncher::new(deps.clone());
    let req = AgentRunRequest {
        principal,
        channel_instance: "chan-a".into(),
        conversation_ref: "thread-1".into(),
        turn_id: ctx.turn_id.0.clone(),
        via: "capability:echo".into(),
        token_exp: Utc::now().timestamp() + 125,
        profile: "general".into(),
        task: "go".into(),
        attachments: vec![], ceiling: None, tree: None,
    };
    let outcome = tokio::time::timeout(HANG, launcher.start(req)).await.unwrap();
    assert!(matches!(outcome, AgentRunOutcome::Ok(_)), "{outcome:?}");
    let preview: String = sqlx::query_scalar("SELECT result_preview FROM agent_run").fetch_one(&pool).await.unwrap();
    assert!(preview.contains(MARKER) && !preview.contains(SECRET), "{preview}");
    assert_eq!(hits(&rules, "key"), 1);
    let rows = audit_rows(&pool).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].3.is_some(), "the pass ran inside the run: {rows:?}");
    let audited: Option<Uuid> = sqlx::query_scalar("SELECT principal FROM authz_audit WHERE via = 'tool_output_rules'").fetch_one(&pool).await.unwrap();
    assert_eq!(audited, Some(principal.0), "the audit row names the run's principal");
}

// ------------------------------------------------------------------------------------------------ delivery

#[tokio::test]
async fn delivery_does_not_rescan_stored_text() {
    // The stored text of a row is whatever its writer left; delivery never scans it. A row written without the filter that holds a
    // matching string is delivered exactly as stored (the rules guard what is stored, not what was stored before them).
    let d = d_world(1, vec![key_rule(&["*"])]).await;
    let row = completed_job(&d.pool, d.principal, "c1", "slow", json!([{"type": "text", "text": format!("stored {SECRET}")}]), false).await;
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    assert!(model_text(&d, &row).contains(&format!("stored {SECRET}")), "the text is delivered as stored");
    assert_eq!(hits(&d.rules, "key"), 0, "no pass counted at delivery");
    assert_eq!(d.rules.scan_counts(), (0, 0, 0), "no scan ran");
    // A row the writer filtered is delivered as the writer left it, still without a scan.
    let d = d_world(1, vec![key_rule(&["*"])]).await;
    let job = create_job_row(&d.pool, d.principal, "chan-1", "c1", "slow", None).await;
    assert!(background::finish_with_rules(&d.pool, &d.rules, &job, ok_json(&format!("found {SECRET}")), &[]).await);
    assert_eq!(hits(&d.rules, "key"), 1);
    let scans = d.rules.scan_counts();
    assert_eq!(tick(&d).await, vec![(job.id, DeliveryOutcome::Started)]);
    let text = model_text(&d, &job);
    assert!(text.contains(MARKER) && !text.contains(SECRET), "{text}");
    assert_eq!(hits(&d.rules, "key"), 1, "delivery added no pass");
    assert_eq!(d.rules.scan_counts(), scans, "and no scan");
}

#[tokio::test]
async fn delivery_spill_preview_is_filtered() {
    let secret_file = format!("{SECRET} then plain text\n");
    // redact
    let d = d_world(1, vec![key_rule(&["slow"])]).await;
    let row = job_with_output(&d, secret_file.as_bytes()).await;
    assert!(background::finish_with(&d.pool, &row, ok_json("scan finished"), &[]).await);
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    let text = model_text(&d, &row);
    assert!(text.contains(MARKER) && !text.contains(SECRET), "the preview holds the marker, never the string: {text}");
    // the stored file is unchanged and still readable
    let sha = {
        use sha2::Digest;
        format!("{:x}", sha2::Sha256::digest(secret_file.as_bytes()))
    };
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&d.pool, "chan-1", "c1").await.unwrap();
    let got = kubeclaw_store::attachment_handle::resolve(&d.pool, conv, &kubeclaw_store::attachment_handle::handle_for(&sha)).await.unwrap();
    assert_eq!(got.bytes, secret_file.as_bytes(), "the bytes the user receives are untouched");
    assert_eq!(hits(&d.rules, "key"), 1);
    let rows = audit_rows(&d.pool).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].2, format!("redact: slow (task:{})", row.id.0));

    // withhold
    let d = d_world(1, vec![rule("block", "literal", "sk-live-", "withhold", &["slow"], None)]).await;
    let row = job_with_output(&d, secret_file.as_bytes()).await;
    assert!(background::finish_with(&d.pool, &row, ok_json("scan finished"), &[]).await);
    tick(&d).await;
    let text = model_text(&d, &row);
    assert!(text.contains(WITHHELD) && !text.contains(SECRET) && !text.contains("block"), "{text}");

    // a rule scoped to another tool leaves this one's preview alone
    let d = d_world(1, vec![key_rule(&["other"])]).await;
    let row = job_with_output(&d, secret_file.as_bytes()).await;
    assert!(background::finish_with(&d.pool, &row, ok_json("scan finished"), &[]).await);
    tick(&d).await;
    assert!(model_text(&d, &row).contains(SECRET), "a rule scoped to X does not filter Y's preview");
    assert_eq!(d.rules.scan_counts(), (0, 0, 0), "and an inapplicable rule costs no scan");

    // a preview without a hit costs exactly one scan
    let d = d_world(1, vec![key_rule(&["slow"])]).await;
    let row = job_with_output(&d, b"plain text only\n").await;
    assert!(background::finish_with(&d.pool, &row, ok_json("scan finished"), &[]).await);
    tick(&d).await;
    assert!(model_text(&d, &row).contains("plain text only"));
    assert_eq!(d.rules.scan_counts().0, 1, "one RegexSet pass over the preview");
    assert_eq!(hits(&d.rules, "key"), 0);
}

#[tokio::test]
async fn core_text_row_spill_preview_is_filtered_at_delivery() {
    // A timed-out row's result is a fixed core text (never guarded), but a finished output file the job left is still previewed to the
    // model: that preview is filtered like any other.
    let secret_file = format!("{SECRET} then plain text\n");
    let d = d_world(1, vec![key_rule(&["slow"])]).await;
    let row = job_with_output(&d, secret_file.as_bytes()).await;
    sqlx::query("UPDATE task SET status = 'timed_out', ended_at = now(), delivery_status = 'pending', next_attempt_at = now() WHERE id = $1")
        .bind(row.id.0)
        .execute(&d.pool)
        .await
        .unwrap();
    let stored = task::get_task(&d.pool, row.id).await.unwrap().unwrap();
    assert_eq!(stored.status, kubeclaw_store::task::TaskStatus::TimedOut, "positive control: a core-text row");
    assert_eq!(tick(&d).await, vec![(row.id, DeliveryOutcome::Started)]);
    let text = model_text(&d, &row);
    assert!(text.contains(MARKER) && !text.contains(SECRET), "{text}");
    assert_eq!(hits(&d.rules, "key"), 1);
}

/// A guard `ga` on `on_tool_result` answering `answer`; the follow-up runs on the returned deps.
async fn guarded(d: &D, answer: (CallResult, Option<Value>)) -> Arc<TurnDeps> {
    seed_capability(&d.pool, "ga", "http://ga.test/mcp", &[RES]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'ga'")
        .bind(json!({ RES: {"include_content": true} }))
        .execute(&d.pool)
        .await
        .unwrap();
    grant_both(&d.pool, &d.principal, "chan-1", "capability:ga").await;
    let cap = Arc::new(FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer("http://ga.test/mcp", RES, answer.0, answer.1));
    deps_for(&d.pool, d.llm.clone(), d.sink.clone(), cap, &d.rules)
}

fn replace_answer(text: &str) -> (CallResult, Option<Value>) {
    (CallResult { content: json!([{"type": "text", "text": text}]), is_error: false, structured_content: None }, Some(json!({"kubeclaw/verdict": "replace"})))
}

#[tokio::test]
async fn delivery_guard_replace_is_filtered() {
    let d = d_world(1, vec![key_rule(&["*"])]).await;
    let deps = guarded(&d, replace_answer(&format!("summary {SECRET}"))).await;
    let row = completed_job(&d.pool, d.principal, "c1", "slow", json!([{"type": "text", "text": "clean result"}]), false).await;
    let outcomes = tokio::time::timeout(HANG, task_tick_and_wait(&deps)).await.unwrap();
    assert_eq!(outcomes, vec![(row.id, DeliveryOutcome::Started)]);
    let text = model_text(&d, &row);
    assert!(text.contains(&format!("summary {MARKER}")) && !text.contains(SECRET), "{text}");
    assert_eq!(hits(&d.rules, "key"), 1, "the replacement pass is counted");
    let rows = audit_rows(&d.pool).await;
    assert_eq!(rows.len(), 1, "and audited: {rows:?}");
    assert_eq!(rows[0].2, format!("redact: slow (task:{})", row.id.0));

    // A `Withheld` verdict has no replacement text: nothing is scanned.
    let d = d_world(1, vec![key_rule(&["*"])]).await;
    let deny = (CallResult { content: json!([]), is_error: false, structured_content: None }, Some(json!({"kubeclaw/verdict": "deny"})));
    let deps = guarded(&d, deny).await;
    let row = completed_job(&d.pool, d.principal, "c1", "slow", json!([{"type": "text", "text": "clean result"}]), false).await;
    tokio::time::timeout(HANG, task_tick_and_wait(&deps)).await.unwrap();
    assert!(model_text(&d, &row).contains("withheld"), "{}", model_text(&d, &row));
    assert_eq!(d.rules.scan_counts(), (0, 0, 0));

    // A replacement that matches a withhold rule becomes the fixed text.
    let d = d_world(1, vec![rule("block", "literal", "sk-live-", "withhold", &["*"], None)]).await;
    let deps = guarded(&d, replace_answer(&format!("summary {SECRET}"))).await;
    let row = completed_job(&d.pool, d.principal, "c1", "slow", json!([{"type": "text", "text": "clean result"}]), false).await;
    tokio::time::timeout(HANG, task_tick_and_wait(&deps)).await.unwrap();
    let text = model_text(&d, &row);
    assert!(text.contains(WITHHELD) && !text.contains(SECRET), "{text}");
}

#[tokio::test]
async fn double_filter_counts_two_passes() {
    // One pass when the Job's result is stored, one over the guard's replacement at delivery.
    let d = d_world(1, vec![key_rule(&["*"])]).await;
    let deps = guarded(&d, replace_answer(&format!("summary {SECRET}"))).await;
    let job = create_job_row(&d.pool, d.principal, "chan-1", "c1", "slow", None).await;
    assert!(background::finish_with_rules(&d.pool, &d.rules, &job, ok_json(&format!("found {SECRET}")), &[]).await);
    assert_eq!(hits(&d.rules, "key"), 1);
    tokio::time::timeout(HANG, task_tick_and_wait(&deps)).await.unwrap();
    assert_eq!(hits(&d.rules, "key"), 2, "store pass plus delivery pass");
    assert_eq!(audit_rows(&d.pool).await.len(), 2);
    let delivered = task::get_task(&d.pool, job.id).await.unwrap().unwrap();
    assert_eq!(delivered.delivery, DeliveryStatus::Delivered);
}

#[tokio::test]
async fn audit_rows_per_pass_and_hit_rule() {
    let d = d_world(1, vec![key_rule(&["slow"]), rule("block", "literal", "FORBIDDEN", "withhold", &["slow"], None)]).await;
    // redact only
    let a = create_job_row(&d.pool, d.principal, "chan-1", "c1", "slow", None).await;
    assert!(background::finish_with_rules(&d.pool, &d.rules, &a, ok_json(&format!("found {SECRET}")), &[]).await);
    // redact and withhold in one pass: one row per hit rule, in name order
    let b = create_job_row(&d.pool, d.principal, "chan-1", "c1", "slow", None).await;
    assert!(background::finish_with_rules(&d.pool, &d.rules, &b, ok_json(&format!("FORBIDDEN {SECRET}")), &[]).await);
    let rows = audit_rows(&d.pool).await;
    let shape: Vec<(&str, &str, String)> = rows.iter().map(|r| (r.0.as_str(), r.1.as_str(), r.2.clone())).collect();
    assert_eq!(
        shape,
        vec![
            ("tool_output_rule:key", "allow", format!("redact: slow (task:{})", a.id.0)),
            ("tool_output_rule:block", "deny", format!("withhold: slow (task:{})", b.id.0)),
            ("tool_output_rule:key", "allow", format!("redact: slow (task:{})", b.id.0)),
        ],
        "{rows:?}"
    );
    let via: Vec<String> = sqlx::query_scalar("SELECT via FROM authz_audit WHERE resource LIKE 'tool_output_rule:%'").fetch_all(&d.pool).await.unwrap();
    assert!(via.iter().all(|v| v == "tool_output_rules"));

    // An overrun writes one `tool_output_rule:-` row.
    let c = create_job_row(&d.pool, d.principal, "chan-1", "c1", "slow", None).await;
    d.rules.set_test_scan_panic();
    assert!(background::finish_with_rules(&d.pool, &d.rules, &c, ok_json("whatever"), &[]).await);
    let rows = audit_rows(&d.pool).await;
    let last = rows.last().unwrap();
    assert_eq!((last.0.as_str(), last.1.as_str(), last.2.as_str()), ("tool_output_rule:-", "deny", "scan overrun: slow"));
    assert_eq!(stored(&d.pool, c.id.0).await.2, WITHHELD, "an overrun withholds");

    // No row holds a matcher value or matched text.
    let everything: Vec<String> = sqlx::query_scalar("SELECT concat_ws(' ', resource, reason, via, verdict) FROM authz_audit WHERE via = 'tool_output_rules'")
        .fetch_all(&d.pool)
        .await
        .unwrap();
    for row in everything {
        assert!(!row.contains("sk-live") && !row.contains("FORBIDDEN") && !row.contains(SECRET), "{row}");
    }
}

#[tokio::test]
async fn group_member_preview_is_filtered_before_the_member_cap_clips_it() {
    use kubeclaw_coordinator::task::task_tick_groups_and_wait;
    use kubeclaw_store::task_group::{self, JoinOutcome};
    let d = d_world(1, vec![key_rule(&["slow"])]).await;
    // Five members: the per-member cap is 12 800 characters and the result text takes 13 of them, so a preview is clipped at 12 787.
    // The secret starts 7 characters before that cut: unfiltered, the clip would leave its first characters in the text.
    let mut long = "x".repeat(12_780);
    long.push_str(SECRET);
    long.push_str(" tail");
    let mut rows = Vec::new();
    for i in 0..5 {
        let bytes = if i == 0 { long.clone().into_bytes() } else { format!("{SECRET} member {i}").into_bytes() };
        let row = job_with_output(&d, &bytes).await;
        assert!(background::finish_with(&d.pool, &row, ok_json("scan finished"), &[]).await);
        rows.push(row);
    }
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&d.pool, "chan-1", "c1").await.unwrap();
    let ids: Vec<task::TaskId> = rows.iter().map(|r| r.id).collect();
    let group = match task_group::join_group(&d.pool, d.principal, "chan-1", "c1", conv, &ids, 3600).await.unwrap() {
        JoinOutcome::Joined { group } => group,
        other => panic!("{other:?}"),
    };
    assert_eq!(task_group::mark_ready_groups(&d.pool, 20).await.unwrap(), vec![group]);
    let (_, groups) = tokio::time::timeout(HANG, task_tick_groups_and_wait(&d.deps)).await.unwrap();
    assert_eq!(groups, vec![(group, DeliveryOutcome::Started)]);
    for row in &rows {
        let text = model_text(&d, row);
        assert!(!text.contains("sk-live"), "no part of the string reaches the model: {}", &text[text.len().saturating_sub(300)..]);
    }
    assert!(model_text(&d, &rows[1]).contains(MARKER), "a member's preview holds the marker");
    assert_eq!(hits(&d.rules, "key"), 5, "one pass per member preview");
}
