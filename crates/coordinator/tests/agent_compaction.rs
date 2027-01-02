//! Agent run transcripts, task 4 (docs/specs/2026-11-24-v2-agent-run-transcripts.md T8, T9, T11): at the context trigger a run compacts
//! instead of ending (at most MAX_RUN_COMPACTIONS), in both modes; every case that cannot compact ends with the report call as before.
//!
//! The model is a `Router` with three queues: the run's own turns, the summariser's turns (system prompt `kubeclaw-summarize-v1`) and
//! the parent's. The trigger is crossed with a measured prompt size (`Usage`) on a run reply, as `context_exhaustion_returns_a_final_report`.

mod common;

use async_trait::async_trait;
use common::{grant_both, insert_channel, insert_tool, insert_user, rich_deps, RecordingSink};
use futures::StreamExt;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent};
use kubeclaw_coordinator::task::agent_pass;
use kubeclaw_coordinator::turn::agent::{calls_left_note, run_metrics, set_summary_timeout_for_test, FINAL_REPORT_LINE, SYSTEM_PREFIX};
use kubeclaw_coordinator::turn::context::{frame_summary, CARRIED_SUMMARY_LINE, SUMMARIZE_INSTRUCTION, SUMMARIZE_SYSTEM_PROMPT, SUMMARIZE_TAG, SUMMARY_MAX_TOKENS};
use kubeclaw_coordinator::turn::{run_turn, TurnDeps};
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::agent_run::{self, Compacted, RunCounts};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

const START: &str = "kubeclaw/start_agent";
const RUN: &str = "kubeclaw/run_agent";
const CHAN: &str = "chan-a";
const WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(25);

/// Run metrics are process-global: every test takes this lock and asserts deltas.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

enum Turn {
    Events(Vec<StreamEvent>),
    /// Answers `events` after the gate is signalled.
    Gated(Arc<tokio::sync::Notify>, Vec<StreamEvent>),
    Fail,
}

struct Router {
    parent: FakeLlm,
    runs: Mutex<VecDeque<Turn>>,
    sums: Mutex<VecDeque<Turn>>,
    run_reqs: Mutex<Vec<CompletionRequest>>,
    sum_reqs: Mutex<Vec<CompletionRequest>>,
    entered: tokio::sync::Notify,
}

impl Router {
    fn new(parent: Vec<Vec<StreamEvent>>, runs: Vec<Turn>, sums: Vec<Turn>) -> Arc<Self> {
        Arc::new(Router {
            parent: FakeLlm::scripted(parent),
            runs: Mutex::new(runs.into()),
            sums: Mutex::new(sums.into()),
            run_reqs: Mutex::default(),
            sum_reqs: Mutex::default(),
            entered: tokio::sync::Notify::new(),
        })
    }
    fn runs(&self) -> Vec<CompletionRequest> {
        self.run_reqs.lock().unwrap().clone()
    }
    fn sums(&self) -> Vec<CompletionRequest> {
        self.sum_reqs.lock().unwrap().clone()
    }
    async fn wait_runs(&self, n: usize) {
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.entered.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.run_reqs.lock().unwrap().len() >= n {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("fewer than {n} run requests arrived"));
    }
    async fn wait_sums(&self, n: usize) {
        tokio::time::timeout(WAIT, async {
            while self.sum_reqs.lock().unwrap().len() < n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("fewer than {n} summariser requests arrived"));
    }
}

fn stream_of(turn: Option<Turn>) -> anyhow::Result<CompletionStream> {
    match turn.ok_or_else(|| anyhow::anyhow!("Router: no scripted turn"))? {
        Turn::Events(events) => Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok).collect::<Vec<_>>()))),
        Turn::Fail => Err(anyhow::anyhow!("injected model failure")),
        Turn::Gated(gate, events) => Ok(Box::pin(
            futures::stream::once(async move {
                gate.notified().await;
            })
            .flat_map(move |()| futures::stream::iter(events.clone().into_iter().map(Ok).collect::<Vec<_>>())),
        )),
    }
}

#[async_trait]
impl LlmProvider for Router {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let system = req.system.clone().unwrap_or_default();
        if system.starts_with(SUMMARIZE_TAG) {
            let next = self.sums.lock().unwrap().pop_front();
            self.sum_reqs.lock().unwrap().push(req);
            return stream_of(next);
        }
        if !system.starts_with(SYSTEM_PREFIX) {
            return self.parent.complete(req).await;
        }
        let next = self.runs.lock().unwrap().pop_front();
        self.run_reqs.lock().unwrap().push(req);
        self.entered.notify_waiters();
        stream_of(next)
    }
    fn supports_images(&self) -> bool {
        true
    }
}

fn text(t: &str) -> Turn {
    Turn::Events(vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }])
}

/// A tool call whose reply measures a prompt of `measured` tokens (window 200k: the trigger is 150k - 4096).
fn call(id: &str, measured: Option<u32>) -> Turn {
    let mut ev = vec![StreamEvent::ToolCall { id: id.into(), name: "a".into(), arguments: json!({}) }];
    if let Some(m) = measured {
        ev.push(StreamEvent::usage(m, Some(5)));
    }
    ev.push(StreamEvent::End { stop_reason: "tool_use".into() });
    Turn::Events(ev)
}

const OVER: Option<u32> = Some(146_000);

fn job_ok(t: &str) -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": t}], "isError": false}))
}

fn parent_events(name: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall { id: "c1".into(), name: name.into(), arguments: json!({"profile": "general", "task": "go"}) },
        StreamEvent::End { stop_reason: "tool_use".into() },
    ]
}

fn parent_text(t: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }]
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    router: Arc<Router>,
    principal: kubeclaw_store::PrincipalId,
    background: bool,
}

fn instance(pool: &PgPool, router: Arc<Router>) -> Arc<TurnDeps> {
    instance_with(pool, router, HashMap::from([("a".to_string(), job_ok("A-RESULT"))]))
}

fn instance_with(pool: &PgPool, router: Arc<Router>, jobs: HashMap<String, JobResult>) -> Arc<TurnDeps> {
    let mut deps = rich_deps(pool.clone(), router, Arc::new(FakeCapability::new(vec![], Default::default())), Arc::new(RecordingSink::default()));
    deps.jobs = Arc::new(FakeJobRunner::new(jobs));
    deps.background = Arc::new(kubeclaw_coordinator::task::background::BackgroundJobs::new(BackgroundConfig {
        poll_interval: POLL,
        agent_run_lease: Duration::from_secs(60),
        agent_run_max_resumes: 2,
        ..Default::default()
    }));
    Arc::new(deps)
}

/// The world after the parent's turn: a foreground run has run to its end; a background run is `pending` (not claimed yet).
async fn world_unclaimed(background: bool, runs: Vec<Turn>, sums: Vec<Turn>) -> W {
    world_with(background, runs, sums, HashMap::from([("a".to_string(), job_ok("A-RESULT"))])).await
}

async fn world_with(background: bool, runs: Vec<Turn>, sums: Vec<Turn>, jobs: HashMap<String, JobResult>) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, CHAN).await;
    for name in jobs.keys() {
        insert_tool(&pool, name).await;
        grant_both(&pool, &principal, CHAN, &format!("tool:{name}")).await;
    }
    grant_both(&pool, &principal, CHAN, &format!("tool:{}", if background { START } else { RUN })).await;
    grant_both(&pool, &principal, CHAN, "agent:general").await;
    let parent = vec![parent_events(if background { START } else { RUN }), parent_text("started"), parent_text("noted")];
    let router = Router::new(parent, runs, sums);
    let deps = instance_with(&pool, router.clone(), jobs);
    let w = W { pool, _g: g, deps, router, principal, background };
    if !background {
        return w;
    }
    turn(&w).await;
    w
}

async fn turn(w: &W) {
    let ctx = common::turn_ctx(&w.pool, w.principal, CHAN, "thread-1").await;
    tokio::time::timeout(WAIT, run_turn(&w.deps, ctx, Some("hi".to_string()), Vec::new())).await.expect("turn").expect("turn");
}

/// Starts the run: a background run is claimed by the agent pass; a foreground one runs inside the parent's turn.
async fn go(w: &W) {
    if w.background {
        tokio::time::timeout(WAIT, agent_pass(&w.deps)).await.expect("the agent pass");
    } else {
        turn(w).await;
    }
}

async fn idle(w: &W) {
    tokio::time::timeout(WAIT, w.deps.background.wait_agents_idle()).await.expect("the background runs drain");
}

fn mode(w: &W) -> &'static str {
    if w.background {
        "background"
    } else {
        "foreground"
    }
}

fn compactions(w: &W) -> u64 {
    run_metrics::compactions_total("general", mode(w))
}

#[derive(Debug)]
struct Row {
    status: String,
    iterations: i32,
    model_calls: i32,
    compactions: i32,
    through: Option<i32>,
    summary: Option<String>,
}

async fn row(pool: &PgPool) -> Row {
    let r: (String, i32, i32, i32, Option<i32>, Option<String>) = sqlx::query_as(
        "SELECT status, iterations, model_calls, compactions, compacted_through_seq, transcript_summary FROM agent_run",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    Row { status: r.0, iterations: r.1, model_calls: r.2, compactions: r.3, through: r.4, summary: r.5 }
}

async fn stored(pool: &PgPool) -> Vec<(i32, String, Value)> {
    sqlx::query_as("SELECT seq, role, content FROM agent_run_message ORDER BY seq").fetch_all(pool).await.unwrap()
}

/// `(role, first block type or "text")` of a request's messages, and the tool ids they carry.
fn shape(req: &CompletionRequest) -> Vec<String> {
    req.messages
        .iter()
        .map(|m| {
            let role = format!("{:?}", m.role);
            match m.content.as_array().and_then(|a| a.first()) {
                Some(b) => format!("{role}:{}:{}", b["type"].as_str().unwrap_or("?"), b["id"].as_str().or(b["tool_use_id"].as_str()).unwrap_or("")),
                None => format!("{role}:text"),
            }
        })
        .collect()
}

fn framed(summary: &str) -> Value {
    frame_summary(summary, &[]).content
}

/// The previous summary as the summariser receives it: the carried-forward line in front of the framed text.
fn carried(summary: &str) -> Value {
    json!(format!("{CARRIED_SUMMARY_LINE}{}", framed(summary).as_str().unwrap()))
}

const COMPACTED_SHAPE: [&str; 4] = ["User:text", "User:text", "Assistant:tool_use:r2", "Tool:tool_result:r2"];

// ------------------------------------------------------------------------------------------------ tests

async fn a_run_compacts(background: bool) {
    let _s = SERIAL.lock().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let w = world_unclaimed(
        background,
        // A foreground run cannot be inspected mid-flight (it is inside the parent's turn): only a background one is held.
        vec![call("r1", None), call("r2", OVER), if background { Turn::Gated(gate.clone(), vec![StreamEvent::TextDelta("DONE".into()), StreamEvent::End { stop_reason: "end_turn".into() }]) } else { text("DONE") }],
        vec![text("SUMMARY-ONE")],
    )
    .await;
    let before = compactions(&w);
    go(&w).await;
    if background {
        w.router.wait_runs(3).await;
    }

    let sums = w.router.sums();
    assert_eq!(sums.len(), 1, "one summariser call");
    assert!(sums[0].system.as_deref().unwrap().starts_with(SUMMARIZE_TAG));
    assert!(sums[0].tools.is_empty());
    assert_eq!(sums[0].max_tokens, SUMMARY_MAX_TOKENS);
    assert_eq!(sums[0].messages.last().unwrap().content, json!(SUMMARIZE_INSTRUCTION));
    let runs = w.router.runs();
    assert_eq!(sums[0].model, runs[0].model, "the summariser uses the run's model");
    // The summariser saw the first pair (the rows before the cut), not the task row.
    assert_eq!(shape(&sums[0]), ["Assistant:tool_use:r1", "Tool:tool_result:r1", "User:text"]);

    // task row, framed summary (a user message), then the tail: never a split pair, nothing folded stays.
    assert_eq!(shape(&runs[2]), COMPACTED_SHAPE);
    assert_eq!(runs[2].messages[0].content, json!("go"));
    assert_eq!(runs[2].messages[1].content, framed("SUMMARY-ONE"));
    assert_eq!(compactions(&w) - before, 1, "counted once");

    if background {
        let r = row(&w.pool).await;
        assert_eq!((r.compactions, r.through, r.summary.as_deref()), (1, Some(2), Some("SUMMARY-ONE")));
        let rows = stored(&w.pool).await;
        assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), [3, 4], "the folded rows are deleted, the tail stays: {rows:?}");
    }
    if background {
        gate.notify_one();
        idle(&w).await;
    }
    let r = row(&w.pool).await;
    assert_eq!(r.status, "completed", "the run continued and completed: {r:?}");
    // 3 run calls + the summariser call; the summariser is not an iteration.
    assert_eq!((r.iterations, r.model_calls), (3, 4), "{r:?}");
    assert_eq!(compactions(&w) - before, 1);
    if !background {
        assert_eq!((r.compactions, r.through, r.summary), (0, None, None), "a foreground compaction is in memory only");
    } else {
        assert!(stored(&w.pool).await.is_empty(), "the end deleted the transcript");
    }
}

#[tokio::test]
async fn a_run_compacts_instead_of_ending_foreground() {
    a_run_compacts(false).await;
}

#[tokio::test]
async fn a_run_compacts_instead_of_ending_background() {
    a_run_compacts(true).await;
}

#[tokio::test]
async fn a_call_that_compacts_keeps_its_calls_left_note() {
    let _s = SERIAL.lock().await;
    // Limit 3: every call carries the note. The third call compacts first (the second reply crossed the trigger) and is then sent.
    let w = world_unclaimed(false, vec![call("r1", None), call("r2", OVER), text("DONE")], vec![text("SUMMARY-ONE")]).await;
    sqlx::query("UPDATE agent_profile SET max_iterations = 3 WHERE name = 'general'").execute(&w.pool).await.unwrap();
    let before = compactions(&w);
    go(&w).await;
    assert_eq!(compactions(&w) - before, 1, "the third call compacted");
    let runs = w.router.runs();
    assert_eq!(runs.len(), 3);
    assert_eq!(shape(&runs[2]), COMPACTED_SHAPE, "the third request is the compacted one");
    for (i, left) in [(0, 3), (1, 2), (2, 1)] {
        let sys = runs[i].system.as_deref().unwrap();
        assert!(sys.ends_with(&format!("\n\n{}", calls_left_note(left).unwrap())), "call {i}: {sys}");
    }
    let sums = w.router.sums();
    assert!(!sums[0].system.as_deref().unwrap().contains(SYSTEM_PREFIX), "the summariser's prompt is its own");
    assert_eq!(row(&w.pool).await.status, "completed");
}

fn report_turn() -> Turn {
    text("REPORT")
}

async fn assert_report_call(w: &W, status: &str) {
    let runs = w.router.runs();
    let last = runs.last().unwrap();
    assert!(last.tools.is_empty() && last.messages.last().unwrap().content == json!(FINAL_REPORT_LINE), "the last run call is the tool-less report");
    let r = row(&w.pool).await;
    assert_eq!(r.status, status, "{r:?}");
    // The summariser is not an iteration, and neither is the report: model_calls counts every call, iterations only the run's own steps.
    let sums = i32::try_from(w.router.sums().len()).unwrap();
    assert!(r.model_calls <= i32::try_from(runs.len()).unwrap() + sums, "{r:?}");
    // The report replaces the iteration that hit the trigger; the summariser call is never one.
    assert_eq!(r.iterations, i32::try_from(runs.len()).unwrap(), "the summariser stays out of iterations: {r:?}");
}

#[tokio::test]
async fn compaction_falls_back_to_the_report_when_the_cap_is_reached() {
    let _s = SERIAL.lock().await;
    let w = world_unclaimed(true, vec![call("r1", None), call("r2", OVER), report_turn()], vec![text("NEVER")]).await;
    sqlx::query("UPDATE agent_run SET compactions = 3").execute(&w.pool).await.unwrap();
    let before = compactions(&w);
    go(&w).await;
    idle(&w).await;
    assert_eq!(row(&w.pool).await.status, "context_exhausted");
    assert!(w.router.sums().is_empty(), "no summariser call at the cap");
    assert_report_call(&w, "context_exhausted").await;
    assert_eq!(compactions(&w), before);
}

#[tokio::test]
async fn compaction_falls_back_to_the_report_when_the_summariser_fails() {
    let _s = SERIAL.lock().await;
    for fail in [Turn::Fail, text("   ")] {
        let w = world_unclaimed(false, vec![call("r1", None), call("r2", OVER), report_turn()], vec![fail]).await;
        let before = compactions(&w);
        go(&w).await;
        assert_eq!(row(&w.pool).await.status, "context_exhausted");
        assert_eq!(w.router.sums().len(), 1, "the summariser was tried once");
        assert_report_call(&w, "context_exhausted").await;
        assert_eq!(compactions(&w), before, "a failed compaction counts nothing");
    }
}

#[tokio::test]
async fn compaction_falls_back_to_the_report_when_there_is_no_safe_cut() {
    let _s = SERIAL.lock().await;
    // One tool pair after the task row: every cut would split it.
    let w = world_unclaimed(false, vec![call("r1", OVER), report_turn()], vec![text("NEVER")]).await;
    go(&w).await;
    assert_eq!(row(&w.pool).await.status, "context_exhausted");
    assert!(w.router.sums().is_empty(), "nothing to fold: no summariser call");
    assert_report_call(&w, "context_exhausted").await;
}

#[tokio::test]
async fn a_fenced_compaction_stops_the_run() {
    let _s = SERIAL.lock().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let w = world_unclaimed(
        true,
        vec![call("r1", None), call("r2", OVER), report_turn()],
        vec![Turn::Gated(gate.clone(), vec![StreamEvent::TextDelta("SUMMARY".into()), StreamEvent::End { stop_reason: "end_turn".into() }])],
    )
    .await;
    let before = compactions(&w);
    go(&w).await;
    w.router.wait_sums(1).await;
    // The execution changes while the summariser call is held: this execution is now a stale one.
    sqlx::query("UPDATE agent_run SET execution = execution + 1").execute(&w.pool).await.unwrap();
    gate.notify_one();
    idle(&w).await;
    assert_eq!(w.router.runs().len(), 2, "no report call and no further step after a fenced compaction");
    let r = row(&w.pool).await;
    assert_eq!((r.status.as_str(), r.compactions, r.through), ("running", 0, None), "a fenced execution writes nothing");
    assert_eq!(stored(&w.pool).await.len(), 4, "the folded rows are still stored");
    assert_eq!(compactions(&w), before, "a fenced compaction did not happen");
}

#[tokio::test]
async fn resume_after_a_compaction_that_folded_every_stored_row() {
    let _s = SERIAL.lock().await;
    // A runs one tool step and is held in its second model call (rows 1 and 2 are stored).
    let w = world_unclaimed(true, vec![call("r1", None), Turn::Gated(Arc::new(tokio::sync::Notify::new()), vec![])], vec![]).await;
    go(&w).await;
    w.router.wait_runs(2).await;
    let deadline = tokio::time::Instant::now() + WAIT;
    while stored(&w.pool).await.len() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "the step was never stored");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The state a compaction folding every stored row leaves: a summary, the cut at 2, no rows.
    let (id, owner, execution): (Uuid, Uuid, i32) = sqlx::query_as("SELECT id, owner_instance, execution FROM agent_run").fetch_one(&w.pool).await.unwrap();
    let mut conn = w.pool.acquire().await.unwrap();
    let done = agent_run::compact_transcript(&mut conn, id, owner, execution, "SUMMARY-X", 2, &RunCounts::default()).await.unwrap();
    assert!(matches!(done, Compacted::Compacted));
    drop(conn);
    assert!(stored(&w.pool).await.is_empty());
    // A freezes; B resumes.
    w.deps.background.pause_heartbeat(true);
    w.deps.background.disable_self_stop(true);
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 second' WHERE status = 'running'").execute(&w.pool).await.unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    let router_b = Router::new(
        vec![parent_text("peer")],
        vec![call("r2", None), Turn::Gated(gate.clone(), vec![StreamEvent::TextDelta("FINAL".into()), StreamEvent::End { stop_reason: "end_turn".into() }])],
        vec![],
    );
    let b = instance(&w.pool, router_b.clone());
    let before = run_metrics::compactions_total("general", "background");
    tokio::time::timeout(WAIT, agent_pass(&b)).await.expect("the agent pass");
    router_b.wait_runs(2).await;
    let reqs = router_b.runs();
    assert_eq!(reqs[0].messages.len(), 2, "task and summary only");
    assert_eq!(reqs[0].messages[0].content, json!("go"));
    assert_eq!(reqs[0].messages[1].content, framed("SUMMARY-X"));
    assert_eq!(shape(&reqs[1]), ["User:text", "User:text", "Assistant:tool_use:r2", "Tool:tool_result:r2"]);
    let rows = stored(&w.pool).await;
    assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), [3, 4], "the next seq is max(stored, compacted_through) + 1: {rows:?}");
    assert_eq!(run_metrics::compactions_total("general", "background"), before, "a resume compacts nothing");
    gate.notify_one();
    tokio::time::timeout(WAIT, b.background.wait_agents_idle()).await.expect("B drains");
    assert_eq!(row(&w.pool).await.status, "completed");
}

// ------------------------------------------------------------------------------------------------ review fixes

fn tool_result_text(m: &kubeclaw_coordinator::llm::Message) -> String {
    m.content[0]["content"].as_str().unwrap_or_default().to_string()
}

fn fence_token(text: &str) -> String {
    text.lines().next().and_then(|l| l.strip_prefix("BEGIN DATA ")).expect("a BEGIN DATA line").to_string()
}

#[tokio::test]
async fn a_run_compaction_fences_tool_results_and_carries_the_previous_summary() {
    let _s = SERIAL.lock().await;
    let w = world_unclaimed(false, vec![call("r1", None), call("r2", OVER), call("r3", OVER), text("DONE")], vec![text("SUMMARY-ONE"), text("SUMMARY-TWO")]).await;
    go(&w).await;
    let sums = w.router.sums();
    assert_eq!(sums.len(), 2, "two summariser calls");
    let first = tool_result_text(&sums[0].messages[1]);
    let token = fence_token(&first);
    assert_eq!(first, format!("BEGIN DATA {token}\nA-RESULT\nEND DATA {token}"));
    assert_eq!(sums[0].messages[0].content[0]["type"], "tool_use", "no previous summary on the first call: the fold starts with the rows");
    // the second call: the previous summary first, carried forward and never fenced
    let first_input = sums[1].messages[0].content.as_str().expect("a text message").to_string();
    assert_eq!(sums[1].messages[0].content, carried("SUMMARY-ONE"));
    assert!(!first_input.contains("BEGIN DATA") && !first_input.contains("END DATA"));
    let second = sums[1].messages.iter().map(tool_result_text).find(|t| t.starts_with("BEGIN DATA")).expect("a fenced tool result");
    assert_ne!(fence_token(&second), token, "a token per summariser call");
    for m in sums[1].messages.iter().filter(|m| m.content.is_string()) {
        let t = m.content.as_str().unwrap();
        assert!(!t.contains("BEGIN DATA"), "only tool results are fenced: {t}");
    }
}

#[tokio::test]
async fn a_run_compaction_uses_the_same_prompt_constant() {
    let _s = SERIAL.lock().await;
    let w = world_unclaimed(false, vec![call("r1", None), call("r2", OVER), text("DONE")], vec![text("SUMMARY-ONE")]).await;
    go(&w).await;
    assert_eq!(w.router.sums()[0].system.as_deref(), Some(SUMMARIZE_SYSTEM_PROMPT));
}

fn truncated(t: &str) -> Turn {
    Turn::Events(vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "max_tokens".into() }])
}

#[tokio::test]
async fn a_truncated_summary_falls_back_to_the_report() {
    let _s = SERIAL.lock().await;
    let w = world_unclaimed(false, vec![call("r1", None), call("r2", OVER), report_turn()], vec![truncated("SUMMARY-CUT-OFF")]).await;
    let before = compactions(&w);
    go(&w).await;
    assert_eq!(w.router.sums().len(), 1);
    assert_report_call(&w, "context_exhausted").await;
    assert_eq!(compactions(&w), before, "a cut-off summary is never used");
    let last = w.router.runs().pop().unwrap();
    assert!(!serde_json::to_string(&last.messages).unwrap().contains("SUMMARY-CUT-OFF"));
}

struct SummaryTimeout;
impl SummaryTimeout {
    fn set(d: Duration) -> Self {
        set_summary_timeout_for_test(Some(d));
        SummaryTimeout
    }
}
impl Drop for SummaryTimeout {
    fn drop(&mut self) {
        set_summary_timeout_for_test(None);
    }
}

#[tokio::test]
async fn a_hung_summariser_falls_back_to_the_report_not_a_timeout() {
    let _s = SERIAL.lock().await;
    let _t = SummaryTimeout::set(Duration::from_millis(300));
    // The summariser's reply is never released.
    let hung = Turn::Gated(Arc::new(tokio::sync::Notify::new()), vec![StreamEvent::TextDelta("LATE".into()), StreamEvent::End { stop_reason: "end_turn".into() }]);
    let w = world_unclaimed(true, vec![call("r1", None), call("r2", OVER), report_turn()], vec![hung]).await;
    let before = compactions(&w);
    go(&w).await;
    idle(&w).await;
    assert_eq!(w.router.sums().len(), 1, "the summariser was tried once");
    assert_report_call(&w, "context_exhausted").await;
    assert_eq!(compactions(&w), before);
}

/// A tool call whose reply carries `chars` characters of text first: an assistant row that is large, but not measured.
fn big_call(id: &str, chars: usize) -> Turn {
    Turn::Events(vec![
        StreamEvent::TextDelta("w".repeat(chars)),
        StreamEvent::ToolCall { id: id.into(), name: "a".into(), arguments: json!({}) },
        StreamEvent::End { stop_reason: "tool_use".into() },
    ])
}

#[tokio::test]
async fn a_summary_that_does_not_shrink_the_prompt_ends_with_the_report_after_one_call() {
    let _s = SERIAL.lock().await;
    // r1 is tiny, r2 ~100k tokens, r3 ~55k: crossing the trigger folds only r1 (the W/4 tail rule and the front cap), and the summary
    // (capped at W/8 = 25k tokens) is larger than what it replaced. Without the progress check the second fold (r2) would succeed.
    let huge = "word ".repeat(300_000);
    let w = world_unclaimed(
        false,
        vec![call("r1", None), big_call("r2", 400_000), big_call("r3", 220_000), report_turn()],
        vec![text(&huge), text("NEVER-1"), text("NEVER-2")],
    )
    .await;
    let before = compactions(&w);
    go(&w).await;
    assert_eq!(w.router.sums().len(), 1, "one summariser call, not three");
    assert_eq!(compactions(&w) - before, 1);
    let r = row(&w.pool).await;
    assert_eq!(r.status, "context_exhausted", "{r:?}");
}

#[tokio::test]
async fn two_compactions_in_one_run_fold_the_first_summary() {
    let _s = SERIAL.lock().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let w = world_unclaimed(
        true,
        vec![
            call("r1", None),
            call("r2", OVER),
            call("r3", OVER),
            Turn::Gated(gate.clone(), vec![StreamEvent::TextDelta("DONE".into()), StreamEvent::End { stop_reason: "end_turn".into() }]),
        ],
        vec![text("SUMMARY-ONE"), text("SUMMARY-TWO")],
    )
    .await;
    let before = compactions(&w);
    go(&w).await;
    w.router.wait_runs(4).await;
    let sums = w.router.sums();
    assert_eq!(sums.len(), 2);
    assert_eq!(sums[1].messages[0].content, carried("SUMMARY-ONE"), "the second fold takes the first summary, carried forward, as its first input");
    assert_eq!(shape(&sums[1]), ["User:text", "Assistant:tool_use:r2", "Tool:tool_result:r2", "User:text"]);
    let runs = w.router.runs();
    assert_eq!(shape(&runs[3]), ["User:text", "User:text", "Assistant:tool_use:r3", "Tool:tool_result:r3"]);
    assert_eq!(runs[3].messages[0].content, json!("go"));
    assert_eq!(runs[3].messages[1].content, framed("SUMMARY-TWO"));
    assert!(!serde_json::to_string(&runs[3].messages).unwrap().contains("SUMMARY-ONE"));
    let r = row(&w.pool).await;
    assert_eq!((r.compactions, r.through, r.summary.as_deref()), (2, Some(4), Some("SUMMARY-TWO")), "{r:?}");
    assert_eq!(stored(&w.pool).await.iter().map(|r| r.0).collect::<Vec<_>>(), [5, 6]);
    assert_eq!(compactions(&w) - before, 2);
    gate.notify_one();
    idle(&w).await;
    assert_eq!(row(&w.pool).await.status, "completed");
}

#[tokio::test]
async fn a_failed_compaction_write_compacts_memory_and_stores_nothing() {
    let _s = SERIAL.lock().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let w = world_unclaimed(
        true,
        vec![
            call("r1", None),
            call("r2", OVER),
            call("r3", None),
            Turn::Gated(gate.clone(), vec![StreamEvent::TextDelta("DONE".into()), StreamEvent::End { stop_reason: "end_turn".into() }]),
        ],
        vec![text("SUMMARY-ONE")],
    )
    .await;
    sqlx::query("CREATE FUNCTION refuse_summary() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected compaction fault'; END $$").execute(&w.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER refuse_summary BEFORE UPDATE ON agent_run FOR EACH ROW WHEN (NEW.transcript_summary IS NOT NULL) EXECUTE FUNCTION refuse_summary()")
        .execute(&w.pool)
        .await
        .unwrap();
    let before = compactions(&w);
    go(&w).await;
    w.router.wait_runs(4).await;
    // Memory compacted: the request after the failed write is the compacted shape and the run goes on.
    let runs = w.router.runs();
    assert_eq!(runs[2].messages[1].content, framed("SUMMARY-ONE"));
    assert_eq!(compactions(&w) - before, 1);
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let resumable: bool = sqlx::query_scalar("SELECT resumable FROM agent_run").fetch_one(&w.pool).await.unwrap();
        if !resumable {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the row was never marked not resumable");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let r = row(&w.pool).await;
    assert_eq!((r.compactions, r.through, r.summary.as_deref()), (0, None, None), "{r:?}");
    assert_eq!(stored(&w.pool).await.iter().map(|r| r.0).collect::<Vec<_>>(), [1, 2, 3, 4], "the stored rows are not folded");
    gate.notify_one();
    idle(&w).await;
    assert_eq!(row(&w.pool).await.status, "completed");
}

#[tokio::test]
async fn the_cap_is_seeded_across_a_resume() {
    let _s = SERIAL.lock().await;
    let w = world_unclaimed(true, vec![call("r1", None), Turn::Gated(Arc::new(tokio::sync::Notify::new()), vec![])], vec![]).await;
    go(&w).await;
    w.router.wait_runs(2).await;
    let deadline = tokio::time::Instant::now() + WAIT;
    while stored(&w.pool).await.len() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "the step was never stored");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Earlier executions already compacted three times.
    sqlx::query("UPDATE agent_run SET compactions = 3").execute(&w.pool).await.unwrap();
    w.deps.background.pause_heartbeat(true);
    w.deps.background.disable_self_stop(true);
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 second' WHERE status = 'running'").execute(&w.pool).await.unwrap();
    let router_b = Router::new(vec![parent_text("peer")], vec![call("r2", OVER), report_turn()], vec![text("NEVER")]);
    let b = instance(&w.pool, router_b.clone());
    tokio::time::timeout(WAIT, agent_pass(&b)).await.expect("the agent pass");
    tokio::time::timeout(WAIT, b.background.wait_agents_idle()).await.expect("B drains");
    assert!(router_b.sums().is_empty(), "the resumed run is at the cap: no summariser call");
    let last = router_b.runs().pop().unwrap();
    assert!(last.tools.is_empty() && last.messages.last().unwrap().content == json!(FINAL_REPORT_LINE), "the report call");
    assert_eq!(row(&w.pool).await.status, "context_exhausted");
}

#[tokio::test]
async fn an_image_of_a_folded_row_is_not_resent() {
    use base64::Engine;
    let _s = SERIAL.lock().await;
    let png = |seed: u8| {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        v.resize(24, seed);
        base64::engine::general_purpose::STANDARD.encode(v)
    };
    let (img_a, img_b) = (png(1), png(2));
    let result = |data: &str| JobResult::Ok(json!({"content": [{"type": "text", "text": "pic"}, {"type": "image", "data": data, "mimeType": "image/png"}], "isError": false}));
    let jobs = HashMap::from([("a".to_string(), result(&img_a)), ("b".to_string(), result(&img_b))]);
    let call_b = Turn::Events(vec![
        StreamEvent::ToolCall { id: "r2".into(), name: "b".into(), arguments: json!({}) },
        StreamEvent::usage(146_000, Some(5)),
        StreamEvent::End { stop_reason: "tool_use".into() },
    ]);
    let w = world_with(false, vec![call("r1", None), call_b, text("DONE")], vec![text("SUMMARY-ONE")], jobs).await;
    go(&w).await;
    let json_of = |r: &CompletionRequest| serde_json::to_string(&r.messages).unwrap();
    let runs = w.router.runs();
    assert!(json_of(&runs[1]).contains(&img_a), "positive control: the image reaches the model while its row is live");
    assert!(json_of(&runs[2]).contains(&img_b), "the tail's image stays");
    assert!(!json_of(&runs[2]).contains(&img_a), "the folded row's image is gone from the next request");
    assert!(!json_of(&w.router.sums()[0]).contains(&img_a), "the summariser gets a placeholder, not the bytes");
}

// ------------------------------------------------------------------------------------------------ subagent thinking (S3, S4)

/// A tool call preceded by a thinking block of `chars` characters.
fn think_call(id: &str, sig: &str, chars: usize, measured: Option<u32>) -> (Turn, Value) {
    let block = json!({"type": "thinking", "thinking": "t".repeat(chars), "signature": sig});
    let mut ev = vec![StreamEvent::ThinkingBlock(block.clone())];
    let Turn::Events(rest) = call(id, measured) else { unreachable!() };
    ev.extend(rest);
    (Turn::Events(ev), block)
}

fn thinking_blocks_in(req: &CompletionRequest) -> usize {
    req.messages
        .iter()
        .flat_map(|m| m.content.as_array().into_iter().flatten())
        .filter(|b| matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
        .count()
}

/// Three thinking steps (about 30 000 tokens of thinking each); the third reply measures a prompt over the trigger. The kept tail is sized
/// by the render the next prompt carries (thinking kept): two pairs (60 000 tokens) do not fit W/4, so only the last pair is kept; sized
/// on the stripped render both would fit and the cut would fold only the first. The summariser is fed the stripped render, tool-less,
/// with no thinking and no budget; the run's next call replays the kept pair's thinking with the budget.
#[tokio::test]
async fn compaction_in_a_thinking_run_sizes_the_tail_live_and_feeds_the_summariser_without_thinking() {
    let _s = SERIAL.lock().await;
    let (t1, _) = think_call("r1", "S1", 120_000, None);
    let (t2, _) = think_call("r2", "S2", 120_000, None);
    let (t3, b3) = think_call("r3", "S3", 120_000, OVER);
    let mut w = world_unclaimed(false, vec![t1, t2, t3, text("DONE")], vec![text("SUMMARY-ONE")]).await;
    Arc::get_mut(&mut w.deps).expect("no other holder of the deps").thinking_budget = Some(2000);
    go(&w).await;

    let runs = w.router.runs();
    assert_eq!(runs.iter().map(|r| r.thinking_budget).collect::<Vec<_>>(), vec![Some(2000); 4], "every loop call thinks");
    let sums = w.router.sums();
    assert_eq!(sums.len(), 1);
    assert_eq!(sums[0].thinking_budget, None);
    assert_eq!(thinking_blocks_in(&sums[0]), 0, "the summariser never sees thinking");
    assert_eq!(shape(&sums[0]), ["Assistant:tool_use:r1", "Tool:tool_result:r1", "Assistant:tool_use:r2", "Tool:tool_result:r2", "User:text"]);
    // the run's next call: task, summary, and the kept pair with its thinking replayed
    assert_eq!(shape(&runs[3]), ["User:text", "User:text", "Assistant:thinking:", "Tool:tool_result:r3"]);
    assert_eq!(runs[3].messages[2].content[0], b3);
    assert_eq!(runs[3].messages[1].content, framed("SUMMARY-ONE"));
    let r = row(&w.pool).await;
    assert_eq!(r.status, "completed", "{r:?}");
}

/// A second compaction of a thinking run that already has a summary: the summariser gets the first summary and the stripped fold, and the
/// kept pair still replays its signed block with the budget.
#[tokio::test]
async fn a_second_compaction_of_a_thinking_run_keeps_the_last_pairs_signed_block() {
    let _s = SERIAL.lock().await;
    let (t1, _) = think_call("r1", "S1", 100, None);
    let (t2, _) = think_call("r2", "S2", 100, OVER);
    let (t3, b3) = think_call("r3", "S3", 100, OVER);
    let mut w = world_unclaimed(false, vec![t1, t2, t3, text("DONE")], vec![text("SUMMARY-ONE"), text("SUMMARY-TWO")]).await;
    Arc::get_mut(&mut w.deps).expect("no other holder of the deps").thinking_budget = Some(2000);
    go(&w).await;

    let runs = w.router.runs();
    assert_eq!(runs.iter().map(|r| r.thinking_budget).collect::<Vec<_>>(), vec![Some(2000); 4]);
    let sums = w.router.sums();
    assert_eq!(sums.len(), 2);
    assert!(sums.iter().all(|s| s.thinking_budget.is_none() && thinking_blocks_in(s) == 0), "no summariser call sees or asks for thinking");
    assert_eq!(sums[1].messages[0].content, carried("SUMMARY-ONE"));
    assert_eq!(shape(&runs[3]), ["User:text", "User:text", "Assistant:thinking:", "Tool:tool_result:r3"]);
    assert_eq!(runs[3].messages[1].content, framed("SUMMARY-TWO"));
    assert_eq!(runs[3].messages[2].content[0], b3, "the kept pair replays its signed block unchanged");
    assert_eq!(row(&w.pool).await.status, "completed");
}
