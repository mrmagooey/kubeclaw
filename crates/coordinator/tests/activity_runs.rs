//! Task 4 of the v2 activity view (docs/specs/2026-11-27-v2-activity.md 4.2, 4.5, 5.1, errata E1, E4, E6): subagent runs publish into the
//! activity hub. A foreground run's events go into the parent's entry tagged with the run id; a capability-started run and a background
//! run open an entry of their own (`agent_run`); a background run parked on an approval ends its entry `completed` with
//! `run.ended{status:"waiting"}` last, and the resumed execution opens a new entry.
//!
//! The model is a `Router`: the parent's requests go to a scripted `FakeLlm`, a run's take the next script registered under its task text.

mod common;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::approvals_world::{seed_password, Sink, CHAN, PASSWORD};
use common::{grant_both, insert_channel, insert_tool, insert_user, rich_deps};
use kubeclaw_coordinator::activity::event::{EventBody, Outcome};
use kubeclaw_coordinator::activity::{
    self, access::Reader, ActivityHub, EntryKind, TurnSummary, TurnView,
};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{
    CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent,
};
use kubeclaw_coordinator::task::agent_pass;
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::turn::agent::launcher::{
    AgentLauncher, AgentRunOutcome, AgentRunRequest, TurnAgentLauncher,
};
use kubeclaw_coordinator::turn::agent::SYSTEM_PREFIX;
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::turn::run_turn;
use kubeclaw_coordinator::{FakeCapability, McpTool, TurnDeps};
use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const RUN: &str = "kubeclaw/run_agent";
const START: &str = "kubeclaw/start_agent";
const WAIT: Duration = Duration::from_secs(30);

// ------------------------------------------------------------------------------------------------ the model

enum Script {
    Events(Vec<StreamEvent>),
    /// The model call never returns.
    Never,
}

struct Router {
    parent: FakeLlm,
    runs: Mutex<HashMap<String, VecDeque<Script>>>,
}

impl Router {
    fn new(parent: Vec<Vec<StreamEvent>>) -> Self {
        Router {
            parent: FakeLlm::scripted(parent),
            runs: Mutex::default(),
        }
    }
    fn run(self, task: &str, turns: Vec<Vec<StreamEvent>>) -> Self {
        self.runs.lock().unwrap().insert(
            task.to_string(),
            turns.into_iter().map(Script::Events).collect(),
        );
        self
    }
    fn run_never(self, task: &str) -> Self {
        self.runs
            .lock()
            .unwrap()
            .insert(task.to_string(), VecDeque::from([Script::Never]));
        self
    }
}

#[async_trait]
impl LlmProvider for Router {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if !req
            .system
            .as_deref()
            .is_some_and(|s| s.starts_with(SYSTEM_PREFIX))
        {
            return self.parent.complete(req).await;
        }
        let task = req
            .messages
            .first()
            .and_then(|m| m.content.as_str())
            .unwrap_or_default()
            .to_string();
        let next = self
            .runs
            .lock()
            .unwrap()
            .get_mut(&task)
            .and_then(VecDeque::pop_front);
        match next
            .ok_or_else(|| anyhow::anyhow!("Router: no scripted turn for the run of {task:?}"))?
        {
            Script::Events(events) => Ok(Box::pin(futures::stream::iter(
                events.into_iter().map(Ok).collect::<Vec<_>>(),
            ))),
            Script::Never => Ok(Box::pin(futures::stream::pending())),
        }
    }
    fn supports_images(&self) -> bool {
        true
    }
}

fn text_turn(t: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(t.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}

/// A text reply that reports its token usage.
fn text_usage(t: &str, input: u32, output: u32) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(t.to_string()),
        StreamEvent::usage(input, Some(output)),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}

fn calls(list: &[(&str, &str, Value)]) -> Vec<StreamEvent> {
    let mut ev: Vec<StreamEvent> = list
        .iter()
        .map(|(id, name, args)| StreamEvent::ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: args.clone(),
        })
        .collect();
    ev.push(StreamEvent::End {
        stop_reason: "tool_use".into(),
    });
    ev
}

fn run_call<'a>(id: &'a str, profile: &str, task: &str) -> (&'a str, &'static str, Value) {
    (id, RUN, json!({"profile": profile, "task": task}))
}

fn start_call<'a>(id: &'a str, profile: &str, task: &str) -> (&'a str, &'static str, Value) {
    (id, START, json!({"profile": profile, "task": task}))
}

// ------------------------------------------------------------------------------------------------ the world

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    deps: Arc<TurnDeps>,
    jobs: Arc<FakeJobRunner>,
    addr: std::net::SocketAddr,
    token: String,
    http: reqwest::Client,
}

async fn put_profile(
    pool: &PgPool,
    name: &str,
    tools: &[&str],
    max_iterations: i32,
    timeout_seconds: i32,
) {
    agent_profile::put(
        pool,
        &AgentProfile {
            name: name.to_string(),
            description: format!("the {name} profile"),
            system_prompt: "Be brief.".to_string(),
            model: None,
            tools: tools.iter().map(|t| t.to_string()).collect(),
            max_iterations,
            max_output_tokens: None,
            timeout_seconds,
            default_deadline_seconds: 3600,
            thinking_budget_tokens: None,
            modes: AgentMode::Both,
            updated_at: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();
}

/// alice on `chan-1` with `run_agent`, `start_agent`, the registry tool `plain` (held for an hour when `hold`), the capability `mail`
/// whose `send` is approval-gated, and the profiles `worker` (all tools), `nester` (`run_agent` and `plain`), `tiny` (one iteration),
/// `slow` (the shortest budget, 10 s) and `general`.
async fn world(router: Router, hold: bool) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    seed_password(&pool, alice).await;
    insert_channel(&pool, CHAN).await;
    insert_tool(&pool, "plain").await;
    grant_both(&pool, &alice, CHAN, "tool:plain").await;
    common::seed_capability(&pool, "mail", "http://mail.test/mcp", &[]).await;
    sqlx::query(
        "UPDATE capability_manifest SET approval_tools = '[\"send\"]'::jsonb WHERE name = 'mail'",
    )
    .execute(&pool)
    .await
    .unwrap();
    grant_both(&pool, &alice, CHAN, "capability:mail").await;
    grant_both(&pool, &alice, CHAN, &format!("tool:{RUN}")).await;
    grant_both(&pool, &alice, CHAN, &format!("tool:{START}")).await;
    put_profile(&pool, "worker", &["*"], 10, 300).await;
    put_profile(&pool, "general", &["*"], 10, 300).await;
    put_profile(&pool, "nester", &[RUN, "plain"], 10, 300).await;
    put_profile(&pool, "tiny", &["*"], 1, 300).await;
    put_profile(&pool, "slow", &["*"], 10, 10).await;
    for p in ["worker", "general", "nester", "tiny", "slow"] {
        grant_both(&pool, &alice, CHAN, &format!("agent:{p}")).await;
    }
    let out = JobResult::Ok(
        json!({"content": [{"type": "text", "text": "plain-out"}], "isError": false}),
    );
    let mut jobs = FakeJobRunner::new(HashMap::from([("plain".to_string(), out)]));
    if hold {
        jobs = jobs.with_hold("plain", Duration::from_secs(3600));
    }
    let jobs = Arc::new(jobs);
    let send = McpTool {
        name: "send".into(),
        description: "d".into(),
        input_schema: json!({"type": "object", "required": ["to"], "properties": {"to": {"type": "string"}}}), title: None, output_schema: None, annotations: None,
    };
    let results = HashMap::from([(
        "send".to_string(),
        CallResult {
            content: json!([{"type": "text", "text": "mail-sent"}]),
            is_error: false, structured_content: None,
        },
    )]);
    let cap = Arc::new(FakeCapability::new(vec![send], results));
    let turns = Arc::new(TurnControl::default());
    let mut d = rich_deps(
        pool.clone(),
        Arc::new(router),
        cap,
        Arc::new(Sink::default()),
    );
    d.jobs = jobs.clone();
    d.turn_control = turns.clone();
    d.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
        poll_interval: Duration::from_millis(25),
        agent_run_max_resumes: 0,
        ..Default::default()
    }));
    let addr = common::spawn_admin_server_tuned(pool.clone(), turns, |s| s).await;
    let token = common::http_login(addr, "alice", PASSWORD).await;
    W {
        pool,
        _g: g,
        alice,
        deps: Arc::new(d),
        jobs,
        addr,
        token,
        http: reqwest::Client::new(),
    }
}

fn hub(w: &W) -> &Arc<ActivityHub> {
    w.deps.turn_control.activity()
}

fn owner(w: &W) -> Reader {
    Reader {
        principal: w.alice,
        admin: false,
        members: HashSet::new(),
    }
}

fn view(w: &W, turn: &str) -> TurnView {
    hub(w)
        .turn_view(&owner(w), turn)
        .unwrap_or_else(|| panic!("no entry {turn} for the owner"))
}

fn entries(w: &W) -> Vec<TurnSummary> {
    hub(w).visible_summaries(&owner(w), None, None)
}

fn kinds(v: &TurnView) -> Vec<&'static str> {
    v.events.iter().map(|e| e.body.kind()).collect()
}

/// One parent turn (Inbound) in `thread-1`; returns its turn id.
async fn parent_turn(w: &W) -> String {
    let ctx = common::turn_ctx(&w.pool, w.alice, CHAN, "thread-1").await;
    let id = ctx.turn_id.0.clone();
    tokio::time::timeout(
        WAIT,
        run_turn(&w.deps, ctx, Some("hi".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");
    id
}

/// The run labels of the `run.started` events of an entry, in order: `(run id, profile, mode, parent_run_id)`.
fn started_runs(v: &TurnView) -> Vec<(Uuid, String, String, Option<Uuid>)> {
    v.events
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::RunStarted { run, parent_run_id } => Some((
                run.id,
                run.profile.clone(),
                run.mode.clone(),
                *parent_run_id,
            )),
            _ => None,
        })
        .collect()
}

/// `(status, model_calls, tool_calls, input_tokens, output_tokens)` of the `run.ended` of `run`.
fn ended_of(v: &TurnView, run: Uuid) -> (String, u32, u32, u64, u64) {
    let all: Vec<_> = v
        .events
        .iter()
        .filter(|e| e.run_id == Some(run))
        .filter_map(|e| match &e.body {
            EventBody::RunEnded {
                status,
                model_calls,
                tool_calls,
                input_tokens,
                output_tokens,
            } => Some((
                status.clone(),
                *model_calls,
                *tool_calls,
                *input_tokens,
                *output_tokens,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        all.len(),
        1,
        "exactly one run.ended for {run}: {:?}",
        kinds(v)
    );
    all[0].clone()
}

fn outcome(v: &TurnView) -> Outcome {
    v.events
        .iter()
        .rev()
        .find_map(|e| match &e.body {
            EventBody::TurnEnded { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .expect("turn.ended is published")
}

async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..200 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never became true: {what}");
}

async fn pass(w: &W) {
    tokio::time::timeout(WAIT, agent_pass(&w.deps))
        .await
        .expect("the agent pass must not hang");
}

async fn idle(w: &W) {
    tokio::time::timeout(WAIT, w.deps.background.wait_agents_idle())
        .await
        .expect("the background runs drain");
}

// ------------------------------------------------------------------------------------------------ foreground

#[tokio::test]
async fn foreground_run_events_are_tagged_in_the_parent_entry() {
    let router = Router::new(vec![
        calls(&[run_call("c1", "worker", "T1")]),
        text_turn("parent done"),
    ])
    .run(
        "T1",
        vec![calls(&[("r1", "plain", json!({}))]), text_turn("REPORT")],
    );
    let w = world(router, false).await;
    let turn = parent_turn(&w).await;

    let all = entries(&w);
    assert_eq!(
        all.len(),
        1,
        "a foreground run opens no entry of its own: {all:?}"
    );
    assert_eq!(all[0].turn_id, turn);
    let v = view(&w, &turn);
    let runs = started_runs(&v);
    assert_eq!(runs.len(), 1, "{:?}", kinds(&v));
    let (run, profile, mode, parent_run) = runs[0].clone();
    assert_eq!(
        (profile.as_str(), mode.as_str(), parent_run),
        ("worker", "foreground", None)
    );

    // Every event of the run, run.started and run.ended included, carries its id and they are one contiguous block.
    let first = v
        .events
        .iter()
        .position(|e| matches!(e.body, EventBody::RunStarted { .. }))
        .unwrap();
    let last = v
        .events
        .iter()
        .position(|e| matches!(e.body, EventBody::RunEnded { .. }))
        .unwrap();
    assert!(first < last);
    for (i, e) in v.events.iter().enumerate() {
        let inside = (first..=last).contains(&i);
        assert_eq!(
            e.run_id,
            inside.then_some(run),
            "event {i} ({}) of {:?}",
            e.body.kind(),
            kinds(&v)
        );
    }
    // Inner calls have no call_index; the run's model calls are numbered from 1 within the run; the parent's own calls are not mixed in.
    let inner = &v.events[first..=last];
    let inner_tools: Vec<_> = inner
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::ToolStarted {
                tool, call_index, ..
            } => Some((tool.clone(), *call_index)),
            _ => None,
        })
        .collect();
    assert_eq!(inner_tools, vec![("plain".to_string(), None)]);
    let inner_models: Vec<u32> = inner
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::ModelStarted { model_call, .. } => Some(*model_call),
            _ => None,
        })
        .collect();
    assert_eq!(inner_models, vec![1, 2]);
    // The parent's own run_agent call is a normal call of its loop, around the block.
    let parent_tools: Vec<_> = v
        .events
        .iter()
        .filter(|e| e.run_id.is_none())
        .filter_map(|e| match &e.body {
            EventBody::ToolStarted {
                tool, call_index, ..
            } => Some((tool.clone(), *call_index)),
            _ => None,
        })
        .collect();
    assert_eq!(parent_tools, vec![(RUN.to_string(), Some(1))]);
    assert_eq!(outcome(&v), Outcome::Completed);
}

#[tokio::test]
async fn nested_foreground_run_has_parent_run_id() {
    let router = Router::new(vec![
        calls(&[run_call("c1", "nester", "P")]),
        text_turn("root done"),
    ])
    .run(
        "P",
        vec![calls(&[run_call("n1", "worker", "C")]), text_turn("P-done")],
    )
    .run(
        "C",
        vec![calls(&[("r1", "plain", json!({}))]), text_turn("C-report")],
    );
    let w = world(router, false).await;
    let turn = parent_turn(&w).await;

    assert_eq!(entries(&w).len(), 1);
    let v = view(&w, &turn);
    let runs = started_runs(&v);
    assert_eq!(runs.len(), 2, "{:?}", kinds(&v));
    let (p, c) = (runs[0].clone(), runs[1].clone());
    assert_eq!((p.1.as_str(), p.3), ("nester", None));
    assert_eq!(
        (c.1.as_str(), c.3),
        ("worker", Some(p.0)),
        "the child names its parent run"
    );
    // The child's inner call is tagged with the CHILD's id; the parent run's own run_agent call with the parent run's.
    let tagged = |run: Uuid, tool: &str| {
        v.events.iter().any(|e| e.run_id == Some(run) && matches!(&e.body, EventBody::ToolStarted { tool: t, call_index: None, .. } if t == tool))
    };
    assert!(tagged(c.0, "plain"));
    assert!(tagged(p.0, RUN));
    assert!(!tagged(p.0, "plain"));
    // The child's block lies inside the parent run's.
    let end_of = |run: Uuid| {
        v.events
            .iter()
            .position(|e| e.run_id == Some(run) && matches!(e.body, EventBody::RunEnded { .. }))
            .unwrap()
    };
    let start_of = |run: Uuid| {
        v.events
            .iter()
            .position(|e| e.run_id == Some(run) && matches!(e.body, EventBody::RunStarted { .. }))
            .unwrap()
    };
    assert!(start_of(p.0) < start_of(c.0) && end_of(c.0) < end_of(p.0));
}

#[tokio::test]
async fn run_ended_carries_counts_and_status() {
    let router = Router::new(vec![
        calls(&[run_call("c1", "worker", "A")]),
        calls(&[run_call("c2", "tiny", "B")]),
        calls(&[run_call("c3", "slow", "S")]),
        text_turn("parent done"),
    ])
    .run(
        "A",
        vec![
            {
                let mut ev = calls(&[("a1", "plain", json!({}))]);
                ev.insert(
                    1,
                    StreamEvent::usage(100, Some(10)),
                );
                ev
            },
            text_usage("A-report", 200, 20),
        ],
    )
    // `tiny` has one iteration: the call is made, then the run ends `max_iterations` with a closing report.
    .run(
        "B",
        vec![calls(&[("b1", "plain", json!({}))]), text_turn("B-partial")],
    )
    .run_never("S");
    let w = world(router, false).await;
    let turn = parent_turn(&w).await;

    let v = view(&w, &turn);
    let rows: Vec<(Uuid, String, i32, i32, i64, i64)> = sqlx::query_as(
        "SELECT id, status, model_calls, tool_calls, input_tokens, output_tokens FROM agent_run",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    let by_profile = |p: &str| started_runs(&v).into_iter().find(|r| r.1 == p).unwrap().0;
    for (profile, want) in [
        ("worker", "completed"),
        ("tiny", "max_iterations"),
        ("slow", "timed_out"),
    ] {
        let id = by_profile(profile);
        let (status, model_calls, tool_calls, input, output) = ended_of(&v, id);
        assert_eq!(status, want, "{profile}");
        // The event carries what the row records.
        let row = rows.iter().find(|r| r.0 == id).unwrap();
        assert_eq!(row.1, want);
        assert_eq!(
            (
                i64::from(model_calls),
                i64::from(tool_calls),
                i64::try_from(input).unwrap(),
                i64::try_from(output).unwrap()
            ),
            (i64::from(row.2), i64::from(row.3), row.4, row.5),
            "{profile}"
        );
    }
    let (_, model_calls, tool_calls, input, output) = ended_of(&v, by_profile("worker"));
    assert_eq!((model_calls, tool_calls, input, output), (2, 1, 300, 30));
}

#[tokio::test]
async fn cancelled_parent_closes_foreground_run() {
    let router = Router::new(vec![
        calls(&[run_call("c1", "worker", "T1")]),
        text_turn("never"),
    ])
    .run("T1", vec![calls(&[("r1", "plain", json!({}))])]);
    let w = world(router, true).await;
    let ctx = common::turn_ctx(&w.pool, w.alice, CHAN, "thread-1").await;
    let turn = ctx.turn_id.0.clone();
    {
        let fut = run_turn(&w.deps, ctx, Some("hi".to_string()), Vec::new());
        tokio::select! {
            done = fut => panic!("the turn finished before the run's tool was entered: {done:?}"),
            r = tokio::time::timeout(WAIT, w.jobs.wait_for_received("plain", 1)) => r.expect("the run never reached its tool"),
        }
        // The turn future is dropped here: what a parent cancel does.
    }
    eventually("the entry ended", || async {
        hub(&w)
            .turn_view(&owner(&w), &turn)
            .is_some_and(|v| v.summary.ended)
    })
    .await;
    let v = view(&w, &turn);
    let run = started_runs(&v)[0].0;
    assert_eq!(
        ended_of(&v, run),
        ("cancelled".to_string(), 0, 0, 0, 0),
        "{:?}",
        kinds(&v)
    );
    let end = v
        .events
        .iter()
        .position(|e| matches!(e.body, EventBody::RunEnded { .. }))
        .unwrap();
    let turn_end = v
        .events
        .iter()
        .position(|e| matches!(e.body, EventBody::TurnEnded { .. }))
        .unwrap();
    assert!(
        end < turn_end,
        "the run closes before its entry: {:?}",
        kinds(&v)
    );
    assert_eq!(outcome(&v), Outcome::Cancelled);
    // E10: the run's in-flight call is finished (internal_error) before `run.ended`.
    let finished = v
        .events
        .iter()
        .position(|e| {
            e.run_id == Some(run)
                && matches!(&e.body, EventBody::ToolFinished { call_id, code: Some(c), .. }
                    if call_id == "r1" && c == "internal_error")
        })
        .unwrap_or_else(|| panic!("no FINISHED for the run's call: {:?}", kinds(&v)));
    assert!(finished < end, "{:?}", kinds(&v));
    assert_eq!(v.summary.open_tools, 0);
}

#[tokio::test]
async fn run_timeout_closes_its_open_tools() {
    let router = Router::new(vec![
        calls(&[run_call("c1", "slow", "S")]),
        text_turn("parent done"),
    ])
    .run("S", vec![calls(&[("s1", "plain", json!({}))])]);
    // `plain` is held for an hour: only the run's 10 s budget ends the call.
    let w = world(router, true).await;
    let turn = parent_turn(&w).await;
    let v = view(&w, &turn);
    let run = started_runs(&v)[0].0;
    assert_eq!(ended_of(&v, run).0, "timed_out", "{:?}", kinds(&v));
    let end = v
        .events
        .iter()
        .position(|e| matches!(e.body, EventBody::RunEnded { .. }))
        .unwrap();
    let finished = v
        .events
        .iter()
        .position(|e| {
            e.run_id == Some(run)
                && matches!(&e.body, EventBody::ToolFinished { call_id, code: Some(c), .. }
                    if call_id == "s1" && c == "internal_error")
        })
        .unwrap_or_else(|| panic!("no FINISHED for the run's call: {:?}", kinds(&v)));
    assert!(finished < end, "{:?}", kinds(&v));
    assert_eq!(v.summary.open_tools, 0);
}

// ------------------------------------------------------------------------------------------------ capability-started

#[tokio::test]
async fn capability_started_run_gets_its_own_entry() {
    let router = Router::new(vec![]).run(
        "go",
        vec![calls(&[("r1", "plain", json!({}))]), text_turn("REPORT")],
    );
    let w = world(router, false).await;
    let ctx = common::turn_ctx(&w.pool, w.alice, CHAN, "thread-1").await;
    let live = w
        .deps
        .live_turns
        .register(&ctx.turn_id.0, ctx.principal, 0, 4)
        .unwrap();
    // The parent turn's own entry, as `run_turn` would have opened it.
    let parent_info = activity::open_info(&w.deps, &ctx)
        .await
        .expect("the hub is enabled");
    let parent = hub(&w).open(parent_info);
    let launcher = TurnAgentLauncher::new(w.deps.clone());
    let req = AgentRunRequest {
        principal: ctx.principal,
        channel_instance: CHAN.to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: ctx.turn_id.0.clone(),
        via: "capability:echo".to_string(),
        token_exp: chrono::Utc::now().timestamp() + 125,
        profile: "general".to_string(),
        task: "go".to_string(),
        attachments: vec![], ceiling: None, tree: None,
    };
    let out = tokio::time::timeout(WAIT, launcher.start(req))
        .await
        .expect("the launcher must not hang");
    let AgentRunOutcome::Ok(result) = out else {
        panic!("expected a run result, got {out:?}")
    };

    let all = entries(&w);
    assert_eq!(all.len(), 2, "{all:?}");
    let own = all
        .iter()
        .find(|s| s.kind == EntryKind::AgentRun)
        .expect("the run's entry");
    assert_ne!(
        own.turn_id, ctx.turn_id.0,
        "E1: the entry key is fresh, not the parent's turn id"
    );
    assert_eq!(own.parent_turn_id.as_deref(), Some(ctx.turn_id.0.as_str()));
    assert_eq!(
        own.run.as_ref().map(|r| (r.id, r.profile.as_str())),
        Some((result.run_id, "general"))
    );
    assert_eq!(
        (own.conversation_id, own.channel_instance.as_str()),
        (ctx.conversation.0, CHAN)
    );
    assert!(own.ended);
    assert_eq!(own.outcome, Some(Outcome::Completed));
    let v = view(&w, &own.turn_id);
    let k = kinds(&v);
    assert_eq!(&k[..2], ["turn.started", "run.started"], "{k:?}");
    assert_eq!(&k[k.len() - 2..], ["run.ended", "turn.ended"], "{k:?}");
    assert_eq!(ended_of(&v, result.run_id).0, "completed");
    assert!(
        v.events[1..k.len() - 1]
            .iter()
            .all(|e| e.run_id == Some(result.run_id)),
        "{k:?}"
    );
    // The parent's entry gained nothing of the run.
    let pv = view(&w, &ctx.turn_id.0);
    assert!(
        pv.events.iter().all(|e| e.run_id.is_none()
            && !matches!(
                e.body,
                EventBody::RunStarted { .. } | EventBody::RunEnded { .. }
            )),
        "{:?}",
        kinds(&pv)
    );
    assert!(!pv.summary.ended);
    parent.end(Outcome::Completed);
    drop(live);
}

// ------------------------------------------------------------------------------------------------ background

/// The entries of kind `agent_run`, oldest first.
fn run_entries(w: &W) -> Vec<TurnSummary> {
    let mut v: Vec<TurnSummary> = entries(w)
        .into_iter()
        .filter(|s| s.kind == EntryKind::AgentRun)
        .collect();
    v.sort_by_key(|s| s.started_at);
    v
}

#[tokio::test]
async fn background_run_gets_an_entry_with_parent_turn_id() {
    let router = Router::new(vec![
        calls(&[
            start_call("c1", "worker", "BG"),
            start_call("c2", "worker", "BGF"),
        ]),
        text_turn("started"),
    ])
    .run(
        "BG",
        vec![calls(&[("r1", "plain", json!({}))]), text_turn("BG-REPORT")],
    );
    // "BGF" has no script: its model call fails and the run ends `failed`.
    let w = world(router, false).await;
    let parent = parent_turn(&w).await;
    pass(&w).await;
    idle(&w).await;

    let own = run_entries(&w);
    assert_eq!(own.len(), 2, "{:?}", entries(&w));
    let rows: Vec<(Uuid, String, String)> =
        sqlx::query_as("SELECT id, status, task_text FROM agent_run")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    for s in &own {
        assert_ne!(s.turn_id, parent);
        assert_eq!(s.parent_turn_id.as_deref(), Some(parent.as_str()));
        assert_eq!(
            (
                s.conversation_id,
                s.channel_instance.as_str(),
                s.conversation_ref.as_str()
            ),
            (view(&w, &parent).summary.conversation_id, CHAN, "thread-1")
        );
        assert_eq!(s.owner.as_deref(), Some("alice"));
        assert!(s.ended);
        let run = s.run.as_ref().expect("the entry carries its run label");
        assert_eq!(run.mode, "background");
        let row = rows.iter().find(|r| r.0 == run.id).unwrap();
        let want = match row.1.as_str() {
            "completed" => Outcome::Completed,
            "failed" => Outcome::Failed,
            other => panic!("unexpected run status {other}"),
        };
        assert_eq!(
            s.outcome,
            Some(want),
            "turn.ended follows the run status ({})",
            row.1
        );
        let v = view(&w, &s.turn_id);
        let k = kinds(&v);
        assert_eq!(&k[..2], ["turn.started", "run.started"], "{k:?}");
        assert_eq!(&k[k.len() - 2..], ["run.ended", "turn.ended"], "{k:?}");
        assert_eq!(ended_of(&v, run.id).0, row.1);
        assert_eq!(started_runs(&v)[0].3, None);
    }
    assert!(
        rows.iter().any(|r| r.1 == "completed") && rows.iter().any(|r| r.1 == "failed"),
        "{rows:?}"
    );
    // The parent's entry holds neither the runs' events nor their entries' keys as runs.
    let pv = view(&w, &parent);
    assert!(
        pv.events
            .iter()
            .all(|e| e.run_id.is_none() && !matches!(e.body, EventBody::RunStarted { .. })),
        "{:?}",
        kinds(&pv)
    );
}

/// The parked-run world: the run `PK` calls the gated `mail__send`, which parks it on an approval.
async fn parked_world(runs: Vec<Vec<StreamEvent>>) -> W {
    let router = Router::new(vec![
        calls(&[start_call("c1", "worker", "PK")]),
        text_turn("started"),
    ])
    .run("PK", runs);
    let w = world(router, false).await;
    w
}

async fn run_status(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT status FROM agent_run")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn wait_status(pool: &PgPool, status: &str) {
    tokio::time::timeout(WAIT, async {
        while run_status(pool).await != status {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the run never became {status}"));
}

#[tokio::test]
async fn parked_background_approval_goes_to_the_run_entry() {
    let w = parked_world(vec![
        calls(&[("g", "mail__send", json!({"to": "x@y"}))]),
        text_turn("REPORT"),
    ])
    .await;
    let parent = parent_turn(&w).await;
    pass(&w).await;
    wait_status(&w.pool, "waiting").await;
    idle(&w).await;

    let own = run_entries(&w);
    assert_eq!(own.len(), 1, "{:?}", entries(&w));
    let run_entry = own[0].turn_id.clone();
    let v = view(&w, &run_entry);
    let k = kinds(&v);
    // The pending approval is in the RUN's entry, tagged with the run, parked; the entry then ends `completed` with `waiting` last (E6).
    let pending: Vec<_> = v
        .events
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::ApprovalPending { parked, tool, .. } => {
                Some((*parked, tool.clone(), e.run_id))
            }
            _ => None,
        })
        .collect();
    let run = own[0].run.as_ref().unwrap().id;
    assert_eq!(
        pending,
        vec![(true, "mail__send".to_string(), Some(run))],
        "{k:?}"
    );
    assert_eq!(&k[k.len() - 2..], ["run.ended", "turn.ended"], "{k:?}");
    assert_eq!(ended_of(&v, run).0, "waiting");
    assert_eq!(outcome(&v), Outcome::Completed);
    let at = |kind: &str| k.iter().position(|x| *x == kind).unwrap();
    assert!(at("approval.created") < at("run.ended"), "{k:?}");
    // Not in the parent's entry.
    let pv = view(&w, &parent);
    assert!(
        !kinds(&pv).iter().any(|x| x.starts_with("approval.")),
        "{:?}",
        kinds(&pv)
    );
    assert_eq!(pv.summary.pending_approvals, 0);

    // Decided: the run's entry has ended but is retained, so it takes the `approval.resolved` (erratum E8) and stays ended; nothing
    // reaches the parent's entry.
    let (id, sha): (Uuid, String) =
        sqlx::query_as("SELECT id, arguments_sha256 FROM approval_request")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    let before = (v.events.len(), pv.events.len());
    let r = w
        .http
        .post(format!("http://{}/v1/approvals/{id}/decision", w.addr))
        .bearer_auth(&w.token)
        .json(&json!({"decision": "approve", "arguments_sha256": sha}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let after = view(&w, &run_entry);
    assert_eq!(
        (after.events.len(), view(&w, &parent).events.len()),
        (before.0 + 1, before.1)
    );
    assert_eq!(after.events.last().unwrap().body.kind(), "approval.resolved");
    assert!(after.summary.ended);
    assert_eq!(after.summary.pending_approvals, 0);
}

#[tokio::test]
async fn resumed_background_run_reuses_nothing_stale() {
    let w = parked_world(vec![
        calls(&[("g", "mail__send", json!({"to": "x@y"}))]),
        text_turn("REPORT"),
    ])
    .await;
    parent_turn(&w).await;
    pass(&w).await;
    wait_status(&w.pool, "waiting").await;
    idle(&w).await;
    let first = run_entries(&w).pop().unwrap();
    let first_events = view(&w, &first.turn_id).events.len();

    let (id, sha): (Uuid, String) =
        sqlx::query_as("SELECT id, arguments_sha256 FROM approval_request")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    let r = w
        .http
        .post(format!("http://{}/v1/approvals/{id}/decision", w.addr))
        .bearer_auth(&w.token)
        .json(&json!({"decision": "approve", "arguments_sha256": sha}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    pass(&w).await;
    idle(&w).await;
    assert_eq!(run_status(&w.pool).await, "completed");

    let own = run_entries(&w);
    assert_eq!(
        own.len(),
        2,
        "the resumed execution opens a fresh entry: {own:?}"
    );
    let (old, new) = (&own[0], &own[1]);
    assert_eq!(old.turn_id, first.turn_id);
    assert_ne!(new.turn_id, old.turn_id);
    assert_eq!(
        new.run.as_ref().map(|r| r.id),
        old.run.as_ref().map(|r| r.id),
        "the same run"
    );
    assert_eq!(new.parent_turn_id, old.parent_turn_id);
    assert!(old.ended && new.ended);
    // The old entry gains only the decision's `approval.resolved` (erratum E8) and nothing of the resume; the new one is a complete run
    // of its own.
    let ov = view(&w, &old.turn_id);
    assert_eq!(ov.events.len(), first_events + 1);
    assert_eq!(ov.events.last().unwrap().body.kind(), "approval.resolved");
    let nv = view(&w, &new.turn_id);
    let k = kinds(&nv);
    assert_eq!(&k[..2], ["turn.started", "run.started"], "{k:?}");
    assert_eq!(&k[k.len() - 2..], ["run.ended", "turn.ended"], "{k:?}");
    assert_eq!(ended_of(&nv, new.run.as_ref().unwrap().id).0, "completed");
    assert_eq!(outcome(&nv), Outcome::Completed);
    assert!(
        !k.contains(&"approval.created"),
        "the old approval is not repeated in the new entry: {k:?}"
    );
}

/// Registers `owner` as the replica serving `w`'s admin router and starts a second replica B over the same database, with its own hub
/// and a forwarder; returns B's address and a token for alice on it.
async fn replica_b(w: &W, owner: Uuid) -> (std::net::SocketAddr, String) {
    use kubeclaw_store::coordinator_instance::{register, NewInstance};
    let new = |id: Uuid, port: u16| NewInstance {
        id,
        pod_name: format!("pod-{id}"),
        pod_ip: "127.0.0.1".into(),
        gateway_port: i32::from(port),
        admin_port: i32::from(port),
        grpc_port: 9004,
        tls: false,
        binary_version: "0.1.0".into(),
        schema_version: i32::try_from(kubeclaw_store::known_schema_version()).unwrap(),
        mode: "active".into(),
    };
    register(&w.pool, &new(owner, w.addr.port())).await.unwrap();
    let b = Uuid::new_v4();
    let fwd = kubeclaw_coordinator::forward::Forwarder::new(
        Arc::new(kubeclaw_coordinator::forward::PgOwners(w.pool.clone())),
        b,
        Duration::from_secs(2),
    );
    let addr = common::spawn_admin_server_tuned(
        w.pool.clone(),
        Arc::new(TurnControl::default()),
        |s| s.with_forwarder(Some(fwd)),
    )
    .await;
    register(&w.pool, &new(b, addr.port())).await.unwrap();
    let token = common::http_login(addr, "alice", PASSWORD).await;
    (addr, token)
}

async fn detail_on(w: &W, addr: std::net::SocketAddr, token: &str, id: &str) -> (u16, Value) {
    let r = w
        .http
        .get(format!("http://{addr}/v1/activity/turns/{id}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn a_capability_started_runs_detail_on_b_is_served_by_its_owner() {
    let router = Router::new(vec![]).run(
        "go",
        vec![calls(&[("r1", "plain", json!({}))]), text_turn("REPORT")],
    );
    let w = world(router, false).await;
    let ctx = common::turn_ctx(&w.pool, w.alice, CHAN, "thread-1").await;
    let _live = w
        .deps
        .live_turns
        .register(&ctx.turn_id.0, ctx.principal, 0, 4)
        .unwrap();
    let parent_info = activity::open_info(&w.deps, &ctx).await.unwrap();
    let _parent = hub(&w).open(parent_info);
    let req = AgentRunRequest {
        principal: ctx.principal,
        channel_instance: CHAN.to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: ctx.turn_id.0.clone(),
        via: "capability:echo".to_string(),
        token_exp: chrono::Utc::now().timestamp() + 125,
        profile: "general".to_string(),
        task: "go".to_string(),
        attachments: vec![], ceiling: None, tree: None,
    };
    let out = tokio::time::timeout(WAIT, TurnAgentLauncher::new(w.deps.clone()).start(req))
        .await
        .unwrap();
    assert!(matches!(out, AgentRunOutcome::Ok(_)), "{out:?}");
    let entry = run_entries(&w).pop().unwrap().turn_id;
    let (recorded, owner): (Option<String>, Option<Uuid>) =
        sqlx::query_as("SELECT activity_turn_id, owner_instance FROM agent_run")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(recorded.as_deref(), Some(entry.as_str()));
    let (addr, token) = replica_b(&w, owner.expect("the run row keeps its owner")).await;
    let (status, v) = detail_on(&w, addr, &token, &entry).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["epoch"], hub(&w).epoch(), "served by the owner's hub");
}

#[tokio::test]
async fn a_parked_runs_entry_on_another_replica_is_404() {
    // Pinned gap (HA R11 Q4): parking clears `owner_instance` and stores no parking replica, so a non-owner has nobody to forward to.
    let w = parked_world(vec![
        calls(&[("g", "mail__send", json!({"to": "x@y"}))]),
        text_turn("REPORT"),
    ])
    .await;
    parent_turn(&w).await;
    pass(&w).await;
    wait_status(&w.pool, "waiting").await;
    idle(&w).await;
    let entry = run_entries(&w).pop().unwrap().turn_id;
    let (recorded, owner): (Option<String>, Option<Uuid>) =
        sqlx::query_as("SELECT activity_turn_id, owner_instance FROM agent_run")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((recorded.as_deref(), owner), (Some(entry.as_str()), None));
    let (addr, token) = replica_b(&w, Uuid::new_v4()).await;
    let (status, _) = detail_on(&w, addr, &token, &entry).await;
    assert_eq!(status, 404);
    // The owner's own hub still has it.
    assert_eq!(detail_on(&w, w.addr, &w.token, &entry).await.0, 200);
}

#[tokio::test]
async fn the_run_start_records_the_activity_turn_id_in_both_modes() {
    // The write is unconditional: this world has no forwarder (single mode), and the column is written all the same.
    let router = Router::new(vec![
        calls(&[start_call("c1", "worker", "BG")]),
        text_turn("started"),
    ])
    .run("BG", vec![text_turn("BG-REPORT")]);
    let w = world(router, false).await;
    let _ = parent_turn(&w).await;
    pass(&w).await;
    idle(&w).await;
    let own = run_entries(&w);
    assert_eq!(own.len(), 1, "{:?}", entries(&w));
    let (run, recorded, owner, execution): (Uuid, Option<String>, Option<Uuid>, i32) =
        sqlx::query_as("SELECT id, activity_turn_id, owner_instance, execution FROM agent_run")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(own[0].run.as_ref().unwrap().id, run);
    assert_eq!(recorded.as_deref(), Some(own[0].turn_id.as_str()));
    // A stale execution or a foreign owner leaves the column as it is (the row is made `running` again so only those guards decide).
    sqlx::query("UPDATE agent_run SET status = 'running'")
        .execute(&w.pool)
        .await
        .unwrap();
    let owner = owner.expect("the run row keeps its owner");
    for (who, exec) in [(owner, i64::from(execution) + 1), (Uuid::new_v4(), i64::from(execution))] {
        let moved = kubeclaw_store::agent_run::set_activity_turn_id(&w.pool, run, who, exec, "other")
            .await
            .unwrap();
        assert!(!moved);
    }
    let now: Option<String> = sqlx::query_scalar("SELECT activity_turn_id FROM agent_run")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(now, recorded);
}
