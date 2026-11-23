//! Task 3 of docs/plans/2026-11-23-v2-gateway-agent-runs.md (spec G5, G6, G8, G9): the launcher behind `POST /v1/agent-runs`, called
//! directly (the endpoint is Task 4). The parent turn is a live registration only: no model runs for it.

mod common;

use common::admin_http::{admin_with, get_json, Admin};
use common::{grant_both, insert_channel, insert_tool, insert_user, rich_deps, seed_capability, tool_call, RecordingSink};
use futures::FutureExt;
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::agent::launcher::{AgentLauncher, AgentRunOutcome, AgentRunRequest, TurnAgentLauncher};
use kubeclaw_coordinator::turn::{TurnContext, TurnDeps};
use kubeclaw_coordinator::FakeCapability;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const CHAN: &str = "chan-a";
const VIA: &str = "capability:echo";
const GUARD_URL: &str = "http://guard.test/mcp";
const CALL_HOOK: &str = "kubeclaw.on_tool_call";
const RESULT_HOOK: &str = "kubeclaw.on_tool_result";

fn text_turn(t: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }]
}

fn job_ok(text: &str) -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": text}], "isError": false}))
}

fn user_image(len: usize) -> JobResult {
    use base64::Engine;
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png.resize(len, 1);
    let data = base64::engine::general_purpose::STANDARD.encode(png);
    JobResult::Ok(json!({"content": [
        {"type": "text", "text": "made"},
        {"type": "image", "data": data, "mimeType": "image/png", "annotations": {"audience": ["user"]}},
    ], "isError": false}))
}

struct W {
    pool: PgPool,
    _g: Option<kubeclaw_test_support::Guard>,
    _admin: Option<Admin>,
    launcher: Arc<TurnAgentLauncher>,
    deps: Arc<TurnDeps>,
    jobs: Arc<FakeJobRunner>,
    cap: Arc<FakeCapability>,
    ctx: TurnContext,
    live: Option<kubeclaw_coordinator::turn::live::LiveTurnGuard>,
}

/// A user on `chan-a` who may use `tools`, `kubeclaw/run_agent` and the `general` profile, with a LIVE turn. `llm` scripts the run's model.
async fn world(llm: Vec<Vec<StreamEvent>>, jobs: FakeJobRunner, cap: FakeCapability, tools: &[&str]) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    build(pool, Some(g), None, llm, jobs, cap, tools).await
}

async fn build(
    pool: PgPool,
    g: Option<kubeclaw_test_support::Guard>,
    admin: Option<Admin>,
    llm: Vec<Vec<StreamEvent>>,
    jobs: FakeJobRunner,
    cap: FakeCapability,
    tools: &[&str],
) -> W {
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, CHAN).await;
    for t in tools {
        insert_tool(&pool, t).await;
        grant_both(&pool, &principal, CHAN, &format!("tool:{t}")).await;
    }
    grant_both(&pool, &principal, CHAN, "tool:kubeclaw/run_agent").await;
    grant_both(&pool, &principal, CHAN, "agent:general").await;
    let jobs = Arc::new(jobs);
    let cap = Arc::new(cap);
    let mut deps = rich_deps(pool.clone(), Arc::new(FakeLlm::scripted(llm)), cap.clone(), Arc::new(RecordingSink::default()));
    deps.jobs = jobs.clone();
    let deps = Arc::new(deps);
    let ctx = common::turn_ctx(&pool, principal, CHAN, "thread-1").await;
    let live = deps.live_turns.register(&ctx.turn_id.0, 0, 4).unwrap();
    W { pool, _g: g, _admin: admin, launcher: Arc::new(TurnAgentLauncher::new(deps.clone())), deps, jobs, cap, ctx, live: Some(live) }
}

fn request(w: &W, exp_in: i64) -> AgentRunRequest {
    AgentRunRequest {
        principal: w.ctx.principal,
        channel_instance: CHAN.to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: w.ctx.turn_id.0.clone(),
        via: VIA.to_string(),
        token_exp: chrono::Utc::now().timestamp() + exp_in,
        profile: "general".to_string(),
        task: "go".to_string(),
        attachments: vec![],
    }
}

async fn start(w: &W) -> AgentRunOutcome {
    tokio::time::timeout(Duration::from_secs(30), w.launcher.start(request(w, 125))).await.expect("the launcher must not hang")
}

fn ok(o: AgentRunOutcome) -> kubeclaw_coordinator::turn::agent::launcher::AgentRunResult {
    match o {
        AgentRunOutcome::Ok(r) => r,
        other => panic!("expected a run result, got {other:?}"),
    }
}

fn plain_cap() -> FakeCapability {
    FakeCapability::new(vec![], HashMap::<String, CallResult>::new())
}

fn page_jobs() -> FakeJobRunner {
    FakeJobRunner::new(HashMap::from([("http_get".to_string(), job_ok("PAGE-BODY"))]))
}

async fn row(pool: &PgPool) -> (uuid::Uuid, String, String, Option<String>, String) {
    sqlx::query_as("SELECT id, status, started_by, started_via, result_preview FROM agent_run").fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn happy_path_returns_the_result_block_and_a_completed_row() {
    let llm = vec![tool_call("r1", "http_get", json!({})), text_turn("REPORT")];
    let w = world(llm, page_jobs(), plain_cap(), &["http_get"]).await;
    let r = ok(start(&w).await);
    assert_eq!((r.status.as_str(), r.is_error), ("completed", false));
    assert_eq!(r.content.len(), 1, "{:?}", r.content);
    let text = r.content[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with(&format!("[subagent run {} (profile general) finished: completed; 2 iterations, 1 tool calls;", r.run_id)),
        "{text}"
    );
    assert!(text.ends_with("\nREPORT"), "{text}");
    let (id, status, by, via, preview) = row(&w.pool).await;
    assert_eq!((id, status.as_str(), by.as_str(), via.as_deref()), (r.run_id, "completed", "capability", Some(VIA)));
    assert_eq!(preview, "REPORT", "the preview is the report without the header");
    assert!(w.deps.live_turns.consume_agent_slot(&w.ctx.turn_id.0, 100), "positive control: the turn is still live");
}

#[tokio::test]
async fn turn_end_cancels_a_capability_run() {
    let llm = vec![tool_call("r1", "http_get", json!({}))];
    let jobs = page_jobs().with_hold("http_get", Duration::from_secs(3600));
    let mut w = world(llm, jobs, plain_cap(), &["http_get"]).await;
    let launcher = w.launcher.clone();
    let req = request(&w, 3600);
    let handle = tokio::spawn(async move { launcher.start(req).await });
    tokio::time::timeout(Duration::from_secs(30), w.jobs.wait_for_received("http_get", 1)).map(|r| r.expect("the run never reached its tool")).await;
    // The turn ends (its LiveTurnGuard drops): the run must return promptly, not at the tool's or the deadline's pace.
    let ended = std::time::Instant::now();
    drop(w.live.take());
    let out = tokio::time::timeout(Duration::from_secs(5), handle).await.expect("the run outlived its turn").unwrap();
    assert!(matches!(out, AgentRunOutcome::TurnEnded), "{out:?}");
    assert!(ended.elapsed() < Duration::from_secs(5));
    let (_, status, by, _, _) = row(&w.pool).await;
    assert_eq!((status.as_str(), by.as_str()), ("cancelled", "capability"), "the row is finished, not left running");
    let (tool_calls, model_calls): (i32, i32) = sqlx::query_as("SELECT tool_calls, model_calls FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!((tool_calls, model_calls), (1, 1), "what the run spent is recorded");
}

#[tokio::test]
async fn capability_run_drops_files_with_the_line() {
    let llm = vec![tool_call("r1", "gen", json!({})), text_turn("REPORT")];
    let jobs = FakeJobRunner::new(HashMap::from([("gen".to_string(), user_image(30))]));
    let w = world(llm, jobs, plain_cap(), &["gen"]).await;
    let r = ok(start(&w).await);
    assert_eq!(r.status.as_str(), "completed");
    let text = r.content[0]["text"].as_str().unwrap();
    assert!(text.ends_with("\nREPORT\n[1 file(s) not forwarded: runs started by a capability do not deliver files]"), "{text}");
    assert!(r.content.iter().all(|b| b["type"] != "image" && b["type"] != "resource"), "no file bytes: {:?}", r.content);
    let (_, _, _, _, preview) = row(&w.pool).await;
    assert!(preview.starts_with("REPORT"), "{preview}");
}

#[tokio::test]
async fn inner_hooks_see_the_starter() {
    let llm = vec![tool_call("r1", "http_get", json!({})), text_turn("REPORT")];
    let ok_result = || CallResult { content: json!([]), is_error: false };
    let cap = plain_cap()
        .with_endpoint_answer(GUARD_URL, CALL_HOOK, ok_result(), None)
        .with_endpoint_answer(GUARD_URL, RESULT_HOOK, ok_result(), None);
    let w = world(llm, page_jobs(), cap, &["http_get"]).await;
    seed_capability(&w.pool, "guard", GUARD_URL, &[CALL_HOOK, RESULT_HOOK]).await;
    grant_both(&w.pool, &w.ctx.principal, CHAN, "capability:guard").await;
    ok(start(&w).await);
    let seen: Vec<Value> = w.cap.arguments().into_iter().filter(|(ep, a)| ep == GUARD_URL && a["tool"] == "http_get").map(|(_, a)| a).collect();
    assert!(!seen.is_empty(), "the guard saw the inner call: {:?}", w.cap.arguments());
    for payload in &seen {
        assert_eq!(payload["agent_started_via"], VIA, "{payload}");
        assert_eq!(payload["turn_kind"], "agent_run", "{payload}");
    }
}

#[tokio::test]
async fn inner_notices_are_enqueued_for_the_conversation() {
    let llm = vec![tool_call("r1", "http_get", json!({})), text_turn("REPORT")];
    let cap = plain_cap()
        .with_endpoint_answer(GUARD_URL, RESULT_HOOK, CallResult { content: json!([]), is_error: false }, None)
        .with_notice_per_tool_use(GUARD_URL, RESULT_HOOK, "seen-")
        .with_notice_only_for(&["r1"]);
    let w = world(llm, page_jobs(), cap, &["http_get"]).await;
    seed_capability(&w.pool, "guard", GUARD_URL, &[RESULT_HOOK]).await;
    grant_both(&w.pool, &w.ctx.principal, CHAN, "capability:guard").await;
    ok(start(&w).await);
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT hook, text FROM hook_notice").fetch_all(&w.pool).await.unwrap();
    assert_eq!(rows, vec![("kubeclaw/on_tool_result".to_string(), "seen-r1".to_string())]);
}

#[tokio::test]
async fn admin_view_shows_the_starter() {
    let a = admin_with(&[("read", "admin:agent_runs")]).await;
    let pool = a.pool.clone();
    let llm = vec![text_turn("REPORT")];
    let w = build(pool, None, Some(a), llm, page_jobs(), plain_cap(), &[]).await;
    let r = ok(start(&w).await);
    let admin = w._admin.as_ref().unwrap();
    let (st, v) = get_json(admin, &format!("/admin/agent-runs/{}", r.run_id)).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!((v["started_by"].as_str(), v["started_via"].as_str(), v["status"].as_str()), (Some("capability"), Some(VIA), Some("completed")), "{v}");
    assert_eq!(v["task_text"], "go");
    assert_eq!(v["result_preview"], "REPORT");
}

#[tokio::test]
async fn expired_window_is_refused_with_nothing_spent() {
    let w = world(vec![text_turn("never")], page_jobs(), plain_cap(), &[]).await;
    // Under 15 s + 10 s of life: refused before admission.
    let out = w.launcher.start(request(&w, 24)).await;
    assert!(matches!(out, AgentRunOutcome::Expired), "{out:?}");
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run").fetch_one(&w.pool).await.unwrap();
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'agent:%' OR resource = 'tool:kubeclaw/run_agent'").fetch_one(&w.pool).await.unwrap();
    assert_eq!((runs, audits), (0, 0), "nothing read, audited or recorded");
    assert!(w.deps.live_turns.consume_agent_slot(&w.ctx.turn_id.0, 1), "the slot is untouched");
    // Twin: the same request with a window of exactly 25 s is admitted.
    let out = w.launcher.start(request(&w, 26)).await;
    assert!(matches!(out, AgentRunOutcome::Ok(_)), "{out:?}");
}

#[tokio::test]
async fn an_ended_turn_is_turn_ended_and_a_denied_profile_is_refused_with_the_fixed_text() {
    let mut w = world(vec![text_turn("x")], page_jobs(), plain_cap(), &[]).await;
    let mut denied = request(&w, 125);
    denied.profile = "other".to_string();
    match w.launcher.start(denied).await {
        AgentRunOutcome::Refused(t) => assert_eq!(t, kubeclaw_coordinator::turn::agent::PROFILE_NOT_AVAILABLE),
        other => panic!("{other:?}"),
    }
    drop(w.live.take());
    let out = w.launcher.start(request(&w, 125)).await;
    assert!(matches!(out, AgentRunOutcome::TurnEnded), "{out:?}");
}

#[tokio::test]
async fn launcher_unset_or_dropped_is_unavailable_and_a_second_set_fails() {
    use kubeclaw_coordinator::gateway::{GatewayConfig, GatewayState};
    use kubeclaw_coordinator::turn::live::LiveTurns;
    let pool = PgPool::connect_lazy("postgres://x@127.0.0.1:1/x").unwrap();
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        Some(kubeclaw_broker::KeyRing::generate("k1")),
        Arc::new(LiveTurns::default()),
        GatewayConfig {
            allowed_models: vec!["m".into()],
            max_tokens_cap: 100,
            max_nested_calls_per_turn: 32,
            max_nested_calls_per_task: 256,
            max_depth: 3,
            identity_token_max_bytes: 4096,
            embeddings: None,
            chat: None,
        },
        "http://127.0.0.1:1",
    )
    .unwrap();
    assert!(state.agent_launcher().is_none(), "unset");
    let launcher: Arc<dyn AgentLauncher> = Arc::new(TurnAgentLauncher::new(Arc::new(common::test_deps(pool))));
    state.set_agents(Arc::downgrade(&launcher)).unwrap();
    assert!(state.agent_launcher().is_some(), "positive control: set and alive");
    assert!(state.set_agents(Arc::downgrade(&launcher)).is_err(), "a second set is an error");
    drop(launcher);
    assert!(state.agent_launcher().is_none(), "dropped");
}
