//! Direct tool calls over HTTP (docs/specs/2026-12-05-v2-tool-call-api.md) on a real admin listener: one call runs one tool with no
//! model request, the permission is its own (`api:tool_calls`), an unavailable tool is one refusal that writes nothing, a gated tool
//! parks only when the call asked for approvals, the two APIs over API runs do not serve each other's ids, and a tool-call key
//! authenticates these routes only, for the tools it names.
//!
//! The model behind the wrapped provider has NO scripted turn: any request that reached a real model would fail the run. Calls are
//! executed by driving the agent pass directly. Every refusal test has an accepted twin that differs only in the property under test.

#![allow(dead_code)]

mod common;

use async_trait::async_trait;
use common::approvals_world::{seed_password, PASSWORD};
use common::{
    http_login, insert_tool, insert_user, rich_deps, spawn_admin_server_tuned, RecordingSink,
};
use kubeclaw_coordinator::admin::AdminState;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::direct::{DirectCallProvider, DIRECT_MODEL};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, LlmProvider, StreamEvent};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::{agent_pass, task_tick_and_wait};
use kubeclaw_coordinator::turn::agent::api::ApiRunStarter;
use kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher;
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::registry::{ensure_api_channel, API_CHANNEL_INSTANCE};
use kubeclaw_store::PrincipalId;
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

/// The metric counters are process-global: tests that compare them run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(25);
const ALL: [&str; 7] = [
    "api:agent_runs",
    "api:tool_calls",
    "agent:general",
    "tool:plain",
    "tool:reg_gated",
    "tool:failing",
    "tool:slow",
];
/// How long a `slow` Job stays in flight before it answers.
const SLOW_HOLD: Duration = Duration::from_secs(8);

// ------------------------------------------------------------------------------------------------ the model

/// Each run request pops the next script; `None` never answers.
struct Scripted {
    turns: Mutex<VecDeque<Option<Vec<StreamEvent>>>>,
    requests: Mutex<usize>,
    entered: tokio::sync::Notify,
}

impl Scripted {
    fn new(turns: Vec<Option<Vec<StreamEvent>>>) -> Arc<Self> {
        Arc::new(Scripted {
            turns: Mutex::new(turns.into()),
            requests: Mutex::new(0),
            entered: tokio::sync::Notify::new(),
        })
    }
    async fn wait_requests(&self, n: usize) {
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.entered.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if *self.requests.lock().unwrap() >= n {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("fewer than {n} model requests arrived"));
    }
}

#[async_trait]
impl LlmProvider for Scripted {
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        *self.requests.lock().unwrap() += 1;
        self.entered.notify_waiters();
        match self.turns.lock().unwrap().pop_front() {
            Some(Some(events)) => Ok(Box::pin(futures::stream::iter(
                events.into_iter().map(Ok).collect::<Vec<_>>(),
            ))),
            Some(None) => Ok(Box::pin(futures::stream::pending())),
            None => Err(anyhow::anyhow!("Scripted: no scripted turn left")),
        }
    }
    fn supports_images(&self) -> bool {
        true
    }
}

/// Records every request the run sends, in front of the direct-call provider (which answers the direct model in process).
struct Tap {
    inner: Arc<dyn LlmProvider>,
    requests: Mutex<Vec<CompletionRequest>>,
}

#[async_trait]
impl LlmProvider for Tap {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        self.requests.lock().unwrap().push(req.clone());
        self.inner.complete(req).await
    }
    fn supports_images(&self) -> bool {
        self.inner.supports_images()
    }
    fn supports_document(&self, mime: &str) -> bool {
        self.inner.supports_document(mime)
    }
    fn supports_images_for(&self, model: &str) -> bool {
        self.inner.supports_images_for(model)
    }
    fn supports_document_for(&self, model: &str, mime: &str) -> bool {
        self.inner.supports_document_for(model, mime)
    }
    fn provider_label(&self) -> &str {
        self.inner.provider_label()
    }
}

fn text(t: &str) -> Option<Vec<StreamEvent>> {
    Some(vec![
        StreamEvent::TextDelta(t.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ])
}

fn tool_call(id: &str, name: &str) -> Option<Vec<StreamEvent>> {
    Some(vec![
        StreamEvent::ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: json!({}),
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ])
}

// ------------------------------------------------------------------------------------------------ the world

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    /// The only strong reference to the starter (the admin state holds a `Weak`).
    _launcher: Arc<TurnAgentLauncher>,
    llm: Arc<Scripted>,
    /// The runner `deps.jobs` holds (to read what it was asked to run).
    jobs: Arc<FakeJobRunner>,
    tap: Arc<Tap>,
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    ann: PrincipalId,
    ann_token: String,
    bob_token: String,
}

/// Which of the two operator steps and the user grants are in place (spec 8.1).
#[derive(Clone, Copy)]
struct Setup {
    user: bool,
    binding: bool,
    ceiling: bool,
}

const FULL: Setup = Setup {
    user: true,
    binding: true,
    ceiling: true,
};

/// One role with `invoke` on `resources`, bound to the users and to `kubeclaw-api` and set as its ceiling, as `setup` says.
async fn grant_api(pool: &PgPool, users: &[PrincipalId], setup: Setup) {
    let id = Uuid::new_v4();
    let name = format!("api-runner-{id}");
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(id)
        .bind(&name)
        .execute(pool)
        .await
        .unwrap();
    for r in ALL {
        sqlx::query(
            "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)",
        )
        .bind(id)
        .bind(r)
        .execute(pool)
        .await
        .unwrap();
    }
    let bind = |kind: &'static str, subject: String| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)",
            )
            .bind(id)
            .bind(kind)
            .bind(subject)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    if setup.user {
        for u in users {
            bind("user", u.0.to_string()).await;
        }
    }
    if setup.binding {
        bind("channel_instance", API_CHANNEL_INSTANCE.to_string()).await;
    }
    if setup.ceiling {
        sqlx::query("UPDATE channel_instance SET ceiling_role = $1 WHERE id = $2")
            .bind(&name)
            .bind(API_CHANNEL_INSTANCE)
            .execute(pool)
            .await
            .unwrap();
    }
}

fn job_ok(text: &str) -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": text}], "isError": false}))
}

/// `enabled`: `KUBECLAW_AGENT_RUN_API`; `starter`: whether a live starter is wired; `tune` adjusts the admin state (caps, waiters).
async fn world_full(
    turns: Vec<Option<Vec<StreamEvent>>>,
    setup: Setup,
    enabled: bool,
    starter: bool,
    tune: impl FnOnce(AdminState) -> AdminState,
) -> W {
    world_limits(turns, setup, enabled, starter, tune, None).await
}

/// [`world_full`] with the agent-run limits replaced when `limits` is `Some`.
async fn world_limits(
    turns: Vec<Option<Vec<StreamEvent>>>,
    setup: Setup,
    enabled: bool,
    starter: bool,
    tune: impl FnOnce(AdminState) -> AdminState,
    limits: Option<kubeclaw_coordinator::turn::control::AgentRunLimits>,
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    ensure_api_channel(&pool).await.unwrap();
    let ann = insert_user(&pool, "ann").await;
    let bob = insert_user(&pool, "bob").await;
    seed_password(&pool, ann).await;
    seed_password(&pool, bob).await;
    // `other` is registered and granted to nobody.
    for t in ["plain", "reg_gated", "failing", "other", "slow"] {
        insert_tool(&pool, t).await;
    }
    sqlx::query("UPDATE tool_manifest SET requires_approval = true WHERE name = 'reg_gated'")
        .execute(&pool)
        .await
        .unwrap();
    grant_api(&pool, &[ann, bob], setup).await;
    let llm = Scripted::new(turns);
    // As the coordinator wires it: the direct model is answered in process, every other model by the (empty) scripted provider.
    let tap = Arc::new(Tap {
        inner: DirectCallProvider::wrap(llm.clone()),
        requests: Mutex::default(),
    });
    let mut deps = rich_deps(
        pool.clone(),
        tap.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    let jobs = Arc::new(FakeJobRunner::new(HashMap::from([
        ("plain".to_string(), job_ok("plain-out")),
        ("reg_gated".to_string(), job_ok("gated-out")),
        (
            "failing".to_string(),
            JobResult::Ok(
                json!({"content": [{"type": "text", "text": "upstream returned 500"}], "isError": true}),
            ),
        ),
        ("slow".to_string(), job_ok("slow-out")),
    ]))
    .with_hold("slow", SLOW_HOLD));
    deps.jobs = jobs.clone();
    deps.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
        poll_interval: POLL,
        agent_run_max_resumes: 0,
        ..Default::default()
    }));
    let control = TurnControl::new(Duration::from_secs(60));
    deps.turn_control = Arc::new(match limits {
        Some(l) => control.with_agent_run_limits(l),
        None => control,
    });
    let turn_control = deps.turn_control.clone();
    let deps = Arc::new(deps);
    let launcher = Arc::new(TurnAgentLauncher::new(deps.clone()));
    let weak = Arc::downgrade(&(launcher.clone() as Arc<dyn ApiRunStarter>));
    let addr = spawn_admin_server_tuned(pool.clone(), turn_control, move |s| {
        let s = s.with_agent_run_api_enabled(enabled);
        tune(if starter {
            s.with_agent_run_api(weak)
        } else {
            s
        })
    })
    .await;
    let ann_token = http_login(addr, "ann", PASSWORD).await;
    let bob_token = http_login(addr, "bob", PASSWORD).await;
    W {
        pool,
        _g: g,
        deps,
        _launcher: launcher,
        llm,
        jobs,
        tap,
        addr,
        http: reqwest::Client::new(),
        ann,
        ann_token,
        bob_token,
    }
}

async fn world(turns: Vec<Option<Vec<StreamEvent>>>) -> W {
    world_full(turns, FULL, true, true, |s| s).await
}

struct Resp {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: Value,
}

impl Resp {
    fn code(&self) -> Option<&str> {
        self.body["code"].as_str()
    }
}

async fn send(
    w: &W,
    token: Option<&str>,
    method: Method,
    path: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> Resp {
    let mut req = w.http.request(method, format!("http://{}{path}", w.addr));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.unwrap();
    let status = r.status().as_u16();
    let headers = r.headers().clone();
    let bytes = r.bytes().await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Resp {
        status,
        headers,
        body,
    }
}

async fn post_start(w: &W, token: &str, body: Value, key: Option<&str>) -> Resp {
    let headers: Vec<(&str, &str)> = key.map(|k| ("Idempotency-Key", k)).into_iter().collect();
    send(
        w,
        Some(token),
        Method::POST,
        "/v1/agent-runs",
        Some(body),
        &headers,
    )
    .await
}

fn start_body(task: &str) -> Value {
    json!({"profile": "general", "task": task})
}

/// Ann starts a run (202) and the id comes back.
async fn ann_starts(w: &W, task: &str, key: Option<&str>) -> Uuid {
    let r = post_start(w, &w.ann_token, start_body(task), key).await;
    assert_eq!(r.status, 202, "{}", r.body);
    r.body["id"].as_str().unwrap().parse().unwrap()
}

async fn get_run(w: &W, token: &str, id: Uuid) -> Resp {
    send(
        w,
        Some(token),
        Method::GET,
        &format!("/v1/agent-runs/{id}"),
        None,
        &[],
    )
    .await
}

async fn ann_get(w: &W, id: Uuid) -> Resp {
    get_run(w, &w.ann_token.clone(), id).await
}

async fn execute(deps: &Arc<TurnDeps>) {
    tokio::time::timeout(WAIT, agent_pass(deps))
        .await
        .expect("the agent pass must not hang");
    tokio::time::timeout(WAIT, deps.background.wait_agents_idle())
        .await
        .expect("the background runs drain");
}

async fn status_of(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM agent_run WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// Polls the run through the API until its status is `want`.
async fn wait_status(w: &W, id: Uuid, want: &str) -> Value {
    tokio::time::timeout(WAIT, async {
        loop {
            let r = ann_get(w, id).await;
            if r.body["status"] == want {
                return r.body;
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the run never reached {want}"))
}

// ------------------------------------------------------------------------------------------------ helpers of this file

async fn call(w: &W, token: &str, body: Value, key: Option<&str>) -> Resp {
    let headers: Vec<(&str, &str)> = key.map(|k| ("Idempotency-Key", k)).into_iter().collect();
    send(
        w,
        Some(token),
        Method::POST,
        "/v1/tool-calls",
        Some(body),
        &headers,
    )
    .await
}

async fn ann_calls(w: &W, body: Value) -> Uuid {
    let r = call(w, &w.ann_token.clone(), body, None).await;
    assert_eq!(r.status, 202, "{}", r.body);
    r.body["id"].as_str().unwrap().parse().unwrap()
}

async fn get_call(w: &W, token: &str, id: Uuid) -> Resp {
    send(
        w,
        Some(token),
        Method::GET,
        &format!("/v1/tool-calls/{id}"),
        None,
        &[],
    )
    .await
}

async fn rows(w: &W) -> (i64, i64, i64) {
    (
        count(&w.pool, "SELECT count(*) FROM agent_run").await,
        count(&w.pool, "SELECT count(*) FROM task").await,
        count(
            &w.pool,
            "SELECT count(*) FROM conversation WHERE channel_instance_id = 'kubeclaw-api'",
        )
        .await,
    )
}

async fn audit(w: &W, resource: &str, verdict: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND verdict = $2")
        .bind(resource)
        .bind(verdict)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

/// A key of ann's, created over HTTP with her session: `(key, id)`.
async fn ann_key(w: &W, body: Value) -> (String, String) {
    let r = send(
        w,
        Some(&w.ann_token.clone()),
        Method::POST,
        "/v1/api-keys",
        Some(body),
        &[],
    )
    .await;
    assert_eq!(r.status, 201, "{}", r.body);
    (
        r.body["key"].as_str().unwrap().to_string(),
        r.body["id"].as_str().unwrap().to_string(),
    )
}

// ------------------------------------------------------------------------------------------------ one call, one tool, no model

#[tokio::test]
async fn a_call_runs_its_tool_once_with_no_model_request_and_serves_the_tools_result() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let r = call(
        &w,
        &w.ann_token.clone(),
        json!({"tool": "plain", "arguments": {"path": "/get"}}),
        None,
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);
    let id: Uuid = r.body["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        r.headers["location"],
        format!("/v1/tool-calls/{id}").as_str()
    );
    assert_eq!(r.headers["cache-control"], "no-store");
    assert_eq!(
        (
            r.body["tool"].clone(),
            r.body["arguments"].clone(),
            r.body["status"].clone(),
            r.body["approvals"].clone()
        ),
        (
            json!("plain"),
            json!({"path": "/get"}),
            json!("pending"),
            json!(false)
        )
    );
    assert_eq!(
        (
            r.body["result"].clone(),
            r.body["is_error"].clone(),
            r.body["job_name"].clone()
        ),
        (Value::Null, Value::Null, Value::Null)
    );

    execute(&w.deps).await;
    let got = get_call(&w, &w.ann_token.clone(), id).await;
    assert_eq!(got.status, 200, "{}", got.body);
    assert_eq!(
        (
            got.body["status"].clone(),
            got.body["result"].clone(),
            got.body["is_error"].clone(),
            got.body["truncated"].clone()
        ),
        (
            json!("completed"),
            json!("plain-out"),
            json!(false),
            json!(false)
        ),
        "{}",
        got.body
    );
    // The view names the Job the call ran in: the name derived from the call's one registration.
    let (job_id, tool, turn_id): (Uuid, String, String) =
        sqlx::query_as("SELECT job_id, tool, turn_id FROM egress_workload WHERE agent_run_id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    let job_name = kubeclaw_coordinator::jobs::k8s::tool_job_name(&tool, &turn_id, job_id);
    assert!(job_name.starts_with("kubeclaw-tool-plain-"), "{job_name}");
    assert_eq!(got.body["job_name"], json!(job_name), "{}", got.body);
    // ... and it is the Job the runner was asked to create (named from the invocation it received, not from the row).
    assert_eq!(
        w.jobs.job_names_for("plain"),
        vec![Some(job_name)],
        "the runner's Job"
    );
    // No request reached a model, and the tool ran exactly once.
    assert_eq!(*w.llm.requests.lock().unwrap(), 0, "a model was asked");
    let (profile, model, tool_calls): (String, Option<String>, i32) =
        sqlx::query_as("SELECT profile, model, tool_calls FROM agent_run WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (profile.as_str(), model.as_deref(), tool_calls),
        ("kubeclaw-tool-call", Some(DIRECT_MODEL), 1)
    );
    // The same audited authorizations as any tool call: the API permission and the tool, for ann.
    assert!(audit(&w, "api:tool_calls", "allow").await >= 1);
    assert!(audit(&w, "tool:plain", "allow").await >= 1);
    // Nothing of the run view leaks into this API.
    for absent in ["profile", "task", "model_calls", "iterations"] {
        assert!(got.body.get(absent).is_none(), "{absent}: {}", got.body);
    }
}

#[tokio::test]
async fn a_direct_calls_requests_carry_no_calls_left_note() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let r = call(&w, &w.ann_token.clone(), json!({"tool": "plain"}), None).await;
    assert_eq!(r.status, 202, "{}", r.body);
    let id: Uuid = r.body["id"].as_str().unwrap().parse().unwrap();
    execute(&w.deps).await;
    let got = get_call(&w, &w.ann_token.clone(), id).await;
    assert_eq!(
        (got.body["status"].clone(), got.body["result"].clone()),
        (json!("completed"), json!("plain-out")),
        "{}",
        got.body
    );
    // The run's two steps (the call, then its result) are requests to the in-process direct model, with a profile limit of 2: both
    // would be inside the note's window if the note applied.
    let reqs = w.tap.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "the call and its result");
    for req in &reqs {
        assert_eq!(req.model, DIRECT_MODEL);
        let system = req.system.as_deref().unwrap_or_default();
        assert!(
            !system.contains("model calls with tools are left")
                && !system.contains("the last model call in this run that can use tools"),
            "{system}"
        );
    }
    assert_eq!(
        *w.llm.requests.lock().unwrap(),
        0,
        "no request passed to a real model"
    );
}

#[tokio::test]
async fn a_tools_own_error_is_a_completed_call_with_is_error() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let id = ann_calls(&w, json!({"tool": "failing"})).await;
    execute(&w.deps).await;
    let got = get_call(&w, &w.ann_token.clone(), id).await;
    assert_eq!(
        (
            got.body["status"].clone(),
            got.body["is_error"].clone(),
            got.body["result"].clone(),
            got.body["arguments"].clone()
        ),
        (
            json!("completed"),
            json!(true),
            json!("upstream returned 500"),
            json!({})
        ),
        "{}",
        got.body
    );
}

// ------------------------------------------------------------------------------------------------ permission

#[tokio::test]
async fn the_permission_is_its_own_and_neither_api_grants_the_other() {
    let _s = SERIAL.lock().await;
    let w = world(vec![text("report")]).await;
    // Take `api:tool_calls` away (user and ceiling share the one role): tool calls are refused, agent runs still start.
    sqlx::query("DELETE FROM role_permission WHERE resource = 'api:tool_calls'")
        .execute(&w.pool)
        .await
        .unwrap();
    let before = rows(&w).await;
    let r = call(&w, &w.ann_token.clone(), json!({"tool": "plain"}), None).await;
    assert_eq!(
        (r.status, r.code()),
        (403, Some("api_not_permitted")),
        "{}",
        r.body
    );
    assert_eq!(audit(&w, "api:tool_calls", "deny").await, 1);
    assert_eq!(rows(&w).await, before, "a refused call writes no row");
    let run = post_start(&w, &w.ann_token.clone(), start_body("t"), None).await;
    assert_eq!(run.status, 202, "{}", run.body);

    // The reverse: with `api:tool_calls` and without `api:agent_runs`, a call starts and a run does not.
    let w = world(vec![]).await;
    sqlx::query("DELETE FROM role_permission WHERE resource = 'api:agent_runs'")
        .execute(&w.pool)
        .await
        .unwrap();
    let run = post_start(&w, &w.ann_token.clone(), start_body("t"), None).await;
    assert_eq!(
        (run.status, run.code()),
        (403, Some("api_not_permitted")),
        "{}",
        run.body
    );
    let r = call(&w, &w.ann_token.clone(), json!({"tool": "plain"}), None).await;
    assert_eq!(r.status, 202, "{}", r.body);
}

#[tokio::test]
async fn an_unavailable_tool_is_one_refusal_that_writes_and_spends_nothing() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let before = rows(&w).await;
    let quota = count(&w.pool, "SELECT count(*) FROM quota_bucket").await;
    for (why, body) in [
        ("registered, not granted", json!({"tool": "other"})),
        ("unknown", json!({"tool": "no_such_tool"})),
        (
            "approval-gated, approvals not asked",
            json!({"tool": "reg_gated"}),
        ),
        (
            "a built-in is not a registry tool",
            json!({"tool": "kubeclaw/list_tasks"}),
        ),
        (
            "the reserved profile is not a tool",
            json!({"tool": "kubeclaw-tool-call"}),
        ),
    ] {
        let r = call(&w, &w.ann_token.clone(), body, None).await;
        assert_eq!(
            (r.status, r.code()),
            (403, Some("tool_not_available")),
            "{why}: {}",
            r.body
        );
        assert_eq!(
            r.body["message"], "tool not available",
            "{why}: one text for every reason"
        );
    }
    assert_eq!(rows(&w).await, before, "no run, task or conversation");
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM quota_bucket").await,
        quota,
        "no quota bucket was opened or charged"
    );
    // Twin: the granted, ungated tool starts.
    assert_eq!(
        call(&w, &w.ann_token.clone(), json!({"tool": "plain"}), None)
            .await
            .status,
        202
    );
}

// ------------------------------------------------------------------------------------------------ approvals

#[tokio::test]
async fn a_gated_tool_parks_the_call_when_approvals_were_asked_and_a_cancel_ends_it_as_an_error() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let id = ann_calls(
        &w,
        json!({"tool": "reg_gated", "arguments": {"n": 1}, "approvals": true}),
    )
    .await;
    tokio::time::timeout(WAIT, agent_pass(&w.deps))
        .await
        .expect("the agent pass must not hang");
    let parked = tokio::time::timeout(WAIT, async {
        loop {
            let r = get_call(&w, &w.ann_token.clone(), id).await;
            if r.body["status"] == "waiting" {
                return r.body;
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .expect("the call never parked");
    assert!(parked["pending_approval_id"].is_string(), "{parked}");
    assert!(
        parked["last_approval"].is_null(),
        "nothing decided yet: {parked}"
    );
    assert!(
        parked["job_name"].is_null(),
        "no Job before the decision: {parked}"
    );
    assert_eq!(
        (
            parked["result"].clone(),
            parked["is_error"].clone(),
            parked["approvals"].clone()
        ),
        (Value::Null, Value::Null, json!(true))
    );
    // The request is the user's own on /v1/approvals, with the arguments the caller sent.
    let approval = parked["pending_approval_id"].as_str().unwrap();
    let item = send(
        &w,
        Some(&w.ann_token.clone()),
        Method::GET,
        &format!("/v1/approvals/{approval}"),
        None,
        &[],
    )
    .await;
    assert_eq!(item.status, 200, "{}", item.body);
    assert!(
        item.body.to_string().contains("reg_gated")
            && item.body["arguments"].to_string().contains("\"n\""),
        "{}",
        item.body
    );

    let cancelled = send(
        &w,
        Some(&w.ann_token.clone()),
        Method::POST,
        &format!("/v1/tool-calls/{id}/cancel"),
        None,
        &[],
    )
    .await;
    assert!(
        cancelled.status == 202 || cancelled.status == 200,
        "{}",
        cancelled.body
    );
    let ended = tokio::time::timeout(WAIT, async {
        loop {
            tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps))
                .await
                .ok();
            let r = get_call(&w, &w.ann_token.clone(), id).await;
            if r.body["status"] == "cancelled" {
                return r.body;
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .expect("the call never ended cancelled");
    assert_eq!(ended["is_error"], json!(true), "{ended}");
    // The cancel ended the parked request: it is the call's last approval.
    assert_eq!(
        (
            ended["last_approval"]["id"].as_str(),
            ended["last_approval"]["outcome"].as_str()
        ),
        (Some(approval), Some("cancelled")),
        "{ended}"
    );
    assert_eq!(*w.llm.requests.lock().unwrap(), 0);
}

// ------------------------------------------------------------------------------------------------ two APIs, one kind each

#[tokio::test]
async fn each_api_serves_only_its_own_kind() {
    let _s = SERIAL.lock().await;
    let w = world(vec![text("report")]).await;
    let call_id = ann_calls(&w, json!({"tool": "plain"})).await;
    let run_id = ann_starts(&w, "task", None).await;
    execute(&w.deps).await;
    let tok = w.ann_token.clone();

    // A tool call is not an agent run and the reverse: read, cancel and delete are one 404 each way.
    for (method, path) in [
        (Method::GET, format!("/v1/agent-runs/{call_id}")),
        (Method::POST, format!("/v1/agent-runs/{call_id}/cancel")),
        (Method::DELETE, format!("/v1/agent-runs/{call_id}")),
        (Method::GET, format!("/v1/tool-calls/{run_id}")),
        (Method::POST, format!("/v1/tool-calls/{run_id}/cancel")),
        (Method::DELETE, format!("/v1/tool-calls/{run_id}")),
    ] {
        let r = send(&w, Some(&tok), method.clone(), &path, None, &[]).await;
        // A delete of an id that is not (any more) this API's is the repeat of a delete: 204, nothing is touched.
        let want = if method == Method::DELETE { 204 } else { 404 };
        assert_eq!(r.status, want, "{method} {path}: {}", r.body);
    }
    let ids = |r: &Resp| -> Vec<String> {
        r.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_string())
            .collect()
    };
    let runs = send(&w, Some(&tok), Method::GET, "/v1/agent-runs", None, &[]).await;
    assert_eq!(ids(&runs), vec![run_id.to_string()]);
    let calls = send(&w, Some(&tok), Method::GET, "/v1/tool-calls", None, &[]).await;
    assert_eq!(ids(&calls), vec![call_id.to_string()]);
    assert_eq!(calls.body["items"][0]["tool"], "plain");
    assert!(
        calls.body["items"][0].get("arguments").is_none()
            && calls.body["items"][0].get("result").is_none(),
        "{}",
        calls.body
    );
    // Another user sees neither.
    assert_eq!(
        get_call(&w, &w.bob_token.clone(), call_id).await.status,
        404
    );
    // The reserved profile cannot be named on the runs API, nor used as a filter on either.
    let r = post_start(
        &w,
        &tok,
        json!({"profile": "kubeclaw-tool-call", "task": "{\"tool\":\"plain\",\"arguments\":{}}"}),
        None,
    )
    .await;
    assert_eq!(
        (r.status, r.code()),
        (403, Some("agent_not_available")),
        "{}",
        r.body
    );
    for (path, code) in [
        (
            "/v1/agent-runs?profile=kubeclaw-tool-call",
            "invalid_profile",
        ),
        ("/v1/tool-calls?profile=general", "unknown_parameter"),
    ] {
        let r = send(&w, Some(&tok), Method::GET, path, None, &[]).await;
        assert_eq!(
            (r.status, r.code()),
            (400, Some(code)),
            "{path}: {}",
            r.body
        );
    }
    // Own finished call: deleted (204), then gone.
    let del = send(
        &w,
        Some(&tok),
        Method::DELETE,
        &format!("/v1/tool-calls/{call_id}"),
        None,
        &[],
    )
    .await;
    assert_eq!(del.status, 204, "{}", del.body);
    assert_eq!(get_call(&w, &tok, call_id).await.status, 404);
}

#[tokio::test]
async fn a_start_is_idempotent_and_the_body_is_validated() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let tok = w.ann_token.clone();
    let first = call(&w, &tok, json!({"tool": "plain"}), Some("k1")).await;
    assert_eq!(first.status, 202, "{}", first.body);
    let again = call(&w, &tok, json!({"tool": "plain"}), Some("k1")).await;
    assert_eq!(
        (again.status, again.body["id"].clone()),
        (200, first.body["id"].clone()),
        "{}",
        again.body
    );
    assert_eq!(count(&w.pool, "SELECT count(*) FROM agent_run").await, 1);

    let before = rows(&w).await;
    for (why, body) in [
        ("no tool", json!({"arguments": {}})),
        ("tool not a string", json!({"tool": 7})),
        ("empty tool", json!({"tool": ""})),
        (
            "arguments not an object",
            json!({"tool": "plain", "arguments": [1]}),
        ),
        (
            "unknown field",
            json!({"tool": "plain", "profile": "general"}),
        ),
        (
            "approvals not a boolean",
            json!({"tool": "plain", "approvals": "yes"}),
        ),
        (
            "too large",
            json!({"tool": "plain", "arguments": {"x": "y".repeat(20_000)}}),
        ),
        ("not an object", json!(["plain"])),
    ] {
        let r = call(&w, &tok, body, None).await;
        let code = match why {
            "no tool" | "tool not a string" | "empty tool" | "too large" => "invalid_tool",
            "arguments not an object" => "invalid_arguments",
            "unknown field" => "unknown_field",
            "approvals not a boolean" => "invalid_approvals",
            "not an object" => "invalid_body",
            other => panic!("a case without an expected code: {other}"),
        };
        assert_eq!((r.status, r.code()), (400, Some(code)), "{why}: {}", r.body);
    }
    assert_eq!(rows(&w).await, before);
    let anon = send(
        &w,
        None,
        Method::POST,
        "/v1/tool-calls",
        Some(json!({"tool": "plain"})),
        &[],
    )
    .await;
    assert_eq!(anon.status, 401);
}

// ------------------------------------------------------------------------------------------------ tool-call keys

#[tokio::test]
async fn a_tool_call_key_works_only_here_and_only_for_the_tools_it_names() {
    let _s = SERIAL.lock().await;
    let w = world(vec![text("report")]).await;
    let (scoped, scoped_id) = ann_key(&w, json!({"name": "only-plain", "tools": ["plain"]})).await;
    let (plain_key, _) = ann_key(&w, json!({"name": "ordinary"})).await;

    // In scope: starts, and the call is ann's.
    let r = call(&w, &scoped, json!({"tool": "plain"}), None).await;
    assert_eq!(r.status, 202, "{}", r.body);
    let id: Uuid = r.body["id"].as_str().unwrap().parse().unwrap();
    // Out of scope, although ann is granted the tool: refused before anything is looked up or written.
    let before = rows(&w).await;
    for body in [
        json!({"tool": "failing"}),
        json!({"tool": "reg_gated", "approvals": true}),
        json!({"tool": "no_such_tool"}),
    ] {
        let r = call(&w, &scoped, body, None).await;
        assert_eq!((r.status, r.code()), (403, Some("key_scope")), "{}", r.body);
    }
    assert_eq!(rows(&w).await, before);
    // Twin: the ordinary key of the same user may call the tool the scoped key may not.
    assert_eq!(
        call(&w, &plain_key, json!({"tool": "failing"}), None)
            .await
            .status,
        202
    );

    // The scoped key reads, lists and cancels ann's calls...
    assert_eq!(get_call(&w, &scoped, id).await.status, 200);
    assert_eq!(
        send(&w, Some(&scoped), Method::GET, "/v1/tool-calls", None, &[])
            .await
            .status,
        200
    );
    // ...and authenticates nothing else: not the runs API, not approvals, not the admin API, not key management.
    for (method, path, body) in [
        (Method::GET, "/v1/agent-runs".to_string(), None),
        (
            Method::POST,
            "/v1/agent-runs".to_string(),
            Some(start_body("t")),
        ),
        (Method::GET, "/v1/approvals".to_string(), None),
        (Method::DELETE, "/v1/session".to_string(), None),
        (Method::GET, "/v1/audit".to_string(), None),
        (Method::GET, "/v1/api-keys".to_string(), None),
        (
            Method::POST,
            "/v1/api-keys".to_string(),
            Some(json!({"name": "x"})),
        ),
        (Method::DELETE, format!("/v1/api-keys/{scoped_id}"), None),
        (
            Method::POST,
            "/v1/password".to_string(),
            Some(json!({"current_password": "x", "new_password": "y"})),
        ),
        (
            Method::DELETE,
            format!("/admin/users/ann/api-keys/{scoped_id}"),
            None,
        ),
    ] {
        let r = send(&w, Some(&scoped), method.clone(), &path, body, &[]).await;
        assert_eq!(
            (r.status, r.code()),
            (403, Some("key_scope")),
            "{method} {path}: {}",
            r.body
        );
    }
    // The one route besides `/v1/tool-calls*` a scoped key reaches: `GET /v1/session` (it describes the key).
    let r = send(&w, Some(&scoped), Method::GET, "/v1/session", None, &[]).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["credential"]["kind"], "api_key");
    assert_eq!(
        r.body["credential"]["tools"],
        json!(["plain"]),
        "{}",
        r.body
    );
    // Twin: the ordinary key is accepted on those routes.
    assert_eq!(
        send(
            &w,
            Some(&plain_key),
            Method::GET,
            "/v1/agent-runs",
            None,
            &[]
        )
        .await
        .status,
        200
    );
    assert_eq!(
        send(&w, Some(&plain_key), Method::GET, "/v1/session", None, &[])
            .await
            .status,
        200
    );

    // The scope narrows; it never grants: a key naming a tool ann is not granted gets the tool refusal.
    let (wide, _) = ann_key(&w, json!({"name": "names-other", "tools": ["other"]})).await;
    let r = call(&w, &wide, json!({"tool": "other"}), None).await;
    assert_eq!(
        (r.status, r.code()),
        (403, Some("tool_not_available")),
        "{}",
        r.body
    );

    // The listing shows the scope; revoking the key ends it.
    let listed = send(
        &w,
        Some(&w.ann_token.clone()),
        Method::GET,
        "/v1/api-keys",
        None,
        &[],
    )
    .await;
    let scopes: Vec<Value> = listed.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["tools"].clone())
        .collect();
    assert!(
        scopes.contains(&json!(["plain"])) && scopes.contains(&Value::Null),
        "{}",
        listed.body
    );
    let del = send(
        &w,
        Some(&w.ann_token.clone()),
        Method::DELETE,
        &format!("/v1/api-keys/{scoped_id}"),
        None,
        &[],
    )
    .await;
    assert!(del.status == 204 || del.status == 200, "{}", del.body);
    assert_eq!(
        call(&w, &scoped, json!({"tool": "plain"}), None)
            .await
            .status,
        401
    );
}

#[tokio::test]
async fn a_scope_is_validated_and_never_combined_with_approvals() {
    let _s = SERIAL.lock().await;
    let w = world(vec![]).await;
    let tok = w.ann_token.clone();
    let many: Vec<String> = (0..65).map(|i| format!("t{i}")).collect();
    for (why, body) in [
        ("empty", json!({"name": "a", "tools": []})),
        ("too many", json!({"name": "b", "tools": many})),
        (
            "duplicate",
            json!({"name": "c", "tools": ["plain", "plain"]}),
        ),
        ("empty name", json!({"name": "d", "tools": [""]})),
        (
            "with approvals",
            json!({"name": "e", "tools": ["plain"], "approvals": true}),
        ),
    ] {
        let r = send(
            &w,
            Some(&tok),
            Method::POST,
            "/v1/api-keys",
            Some(body),
            &[],
        )
        .await;
        assert_eq!(
            (r.status, r.code()),
            (400, Some("invalid_tools")),
            "{why}: {}",
            r.body
        );
    }
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM admin_api_key").await,
        0
    );
    // Twin: 64 names is accepted, and the response shows them.
    let ok: Vec<String> = (0..64).map(|i| format!("t{i}")).collect();
    let r = send(
        &w,
        Some(&tok),
        Method::POST,
        "/v1/api-keys",
        Some(json!({"name": "f", "tools": ok})),
        &[],
    )
    .await;
    assert_eq!(
        (r.status, r.body["tools"].as_array().map(Vec::len)),
        (201, Some(64)),
        "{}",
        r.body
    );
}

// ------------------------------------------------------------------------------------------------ which key made the request

#[tokio::test]
async fn the_key_that_started_a_call_or_a_run_is_named_on_it_and_on_its_approval() {
    let _s = SERIAL.lock().await;
    let w = world(vec![text("report")]).await;
    let (key_a, id_a) = ann_key(&w, json!({"name": "ci-pipeline"})).await;
    let (key_b, id_b) = ann_key(&w, json!({"name": "only-gated", "tools": ["reg_gated"]})).await;
    let label = |id: &str, name: &str| json!({"id": id, "name": name});

    // A call started with a key names that key, at once (the 202) and on every later read; never the key itself.
    let started = call(&w, &key_a, json!({"tool": "plain"}), None).await;
    assert_eq!(started.status, 202, "{}", started.body);
    assert_eq!(
        started.body["api_key"],
        label(&id_a, "ci-pipeline"),
        "{}",
        started.body
    );
    let call_a: Uuid = started.body["id"].as_str().unwrap().parse().unwrap();
    // A call started with the user's session names none.
    let by_session = ann_calls(&w, json!({"tool": "plain"})).await;
    execute(&w.deps).await;
    let tok = w.ann_token.clone();
    assert_eq!(
        get_call(&w, &tok, call_a).await.body["api_key"],
        label(&id_a, "ci-pipeline")
    );
    assert_eq!(
        get_call(&w, &tok, by_session).await.body["api_key"],
        Value::Null
    );
    let listed = send(&w, Some(&tok), Method::GET, "/v1/tool-calls", None, &[]).await;
    let of = |id: Uuid| {
        listed.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id.to_string())
            .unwrap()["api_key"]
            .clone()
    };
    assert_eq!(
        (of(call_a), of(by_session)),
        (label(&id_a, "ci-pipeline"), Value::Null),
        "{}",
        listed.body
    );
    assert!(
        !listed.body.to_string().contains("kcak_"),
        "a view never carries a key"
    );

    // An agent run started with a key names it too, for its owner and for the operator's listing.
    let run = post_start(&w, &key_a, start_body("t"), None).await;
    assert_eq!(
        (run.status, run.body["api_key"].clone()),
        (202, label(&id_a, "ci-pipeline")),
        "{}",
        run.body
    );
    let run_id = run.body["id"].as_str().unwrap().to_string();
    let (kid, kname): (Option<Uuid>, Option<String>) =
        sqlx::query_as("SELECT api_key_id, api_key_name FROM agent_run WHERE id = $1::uuid")
            .bind(&run_id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (kid.map(|k| k.to_string()), kname.as_deref()),
        (Some(id_a.clone()), Some("ci-pipeline"))
    );

    // A parked call's approval says which key asked: the person deciding sees it on /v1/approvals.
    let parked_id = {
        let r = call(
            &w,
            &key_b,
            json!({"tool": "reg_gated", "approvals": true}),
            None,
        )
        .await;
        assert_eq!(
            (r.status, r.body["api_key"].clone()),
            (202, label(&id_b, "only-gated")),
            "{}",
            r.body
        );
        r.body["id"].as_str().unwrap().parse::<Uuid>().unwrap()
    };
    tokio::time::timeout(WAIT, agent_pass(&w.deps))
        .await
        .expect("the agent pass must not hang");
    let approval = tokio::time::timeout(WAIT, async {
        loop {
            let r = get_call(&w, &tok, parked_id).await;
            if let Some(id) = r.body["pending_approval_id"].as_str() {
                return id.to_string();
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .expect("the call never parked");
    let item = send(
        &w,
        Some(&tok),
        Method::GET,
        &format!("/v1/approvals/{approval}"),
        None,
        &[],
    )
    .await;
    assert_eq!(item.status, 200, "{}", item.body);
    assert_eq!(
        item.body["agent_run"]["api_key"],
        label(&id_b, "only-gated"),
        "{}",
        item.body
    );
    let page = send(&w, Some(&tok), Method::GET, "/v1/approvals", None, &[]).await;
    assert_eq!(
        page.body["items"][0]["agent_run"]["api_key"],
        label(&id_b, "only-gated"),
        "{}",
        page.body
    );

    // The name is a snapshot: revoking the key does not take the attribution away.
    let del = send(
        &w,
        Some(&tok),
        Method::DELETE,
        &format!("/v1/api-keys/{id_a}"),
        None,
        &[],
    )
    .await;
    assert!(del.status == 204 || del.status == 200, "{}", del.body);
    assert_eq!(
        get_call(&w, &tok, call_a).await.body["api_key"],
        label(&id_a, "ci-pipeline")
    );
    let _ = send(
        &w,
        Some(&tok),
        Method::POST,
        &format!("/v1/tool-calls/{parked_id}/cancel"),
        None,
        &[],
    )
    .await;
}

// ------------------------------------------------------------------------------------------------ task-bound calls
// docs/specs/2027-01-01-v2-task-bound-tool-calls.md: a call bound to a running capability task runs under the task's scope, is charged to
// the task's user (the subject) and is erased with them, while the key user's grants decide what may be called.

/// A running capability task of `capability` with external id `ext`, owned by `owner` (in an API conversation of the owner's), with the
/// target scope `scope` when given.
async fn engagement(w: &W, owner: Uuid, capability: &str, ext: &str, scope: Option<Value>) -> Uuid {
    use kubeclaw_store::task::{self, CreateOutcome, NewTask};
    let cref = format!("eng:{}", Uuid::new_v4());
    let conv = match kubeclaw_store::conversation::create_api_conversation(
        &w.pool,
        API_CHANNEL_INSTANCE,
        &cref,
        owner,
    )
    .await
    .unwrap()
    {
        kubeclaw_store::conversation::ApiConversation::Created(id) => id,
        other => panic!("{other:?}"),
    };
    let new = NewTask {
        chain_depth: 0,
        source: "capability",
        id: None,
        global_cap: None,
        capability,
        external_id: ext,
        principal: PrincipalId(owner),
        channel_instance: API_CHANNEL_INSTANCE,
        conversation_ref: &cref,
        conversation_id: conv,
        origin_turn_id: "turn-1",
        description: "engagement",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
        scope_from: None,
        budget: None,
        max_running_per_principal: task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
    };
    let CreateOutcome::Created(row) = task::create_task(&w.pool, &new).await.unwrap() else {
        panic!("created")
    };
    if let Some(scope) = scope {
        sqlx::query("UPDATE task SET target_scope = $2, target_scope_root = id WHERE id = $1")
            .bind(row.id.0)
            .bind(scope)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    row.id.0
}

/// `invoke task_call:<capability>`: on `user` (its own role) and/or in the API channel's ceiling role.
async fn grant_task_call(
    w: &W,
    user: PrincipalId,
    capability: &str,
    on_user: bool,
    in_ceiling: bool,
) {
    let resource = format!("task_call:{capability}");
    if on_user {
        common::grant_role(&w.pool, "user", &user.0.to_string(), "invoke", &resource).await;
    }
    if in_ceiling {
        sqlx::query(
            "INSERT INTO role_permission (role_id, verb, resource) \
             SELECT r.id, 'invoke', $1 FROM role r JOIN channel_instance c ON c.ceiling_role = r.name WHERE c.id = $2",
        )
        .bind(&resource)
        .bind(API_CHANNEL_INSTANCE)
        .execute(&w.pool)
        .await
        .unwrap();
    }
}

async fn set_integration(w: &W, user: PrincipalId, on: bool) {
    sqlx::query(r#"UPDATE "user" SET integration = $2 WHERE id = $1"#)
        .bind(user.0)
        .bind(on)
        .execute(&w.pool)
        .await
        .unwrap();
}

fn bound(tool: &str, capability: &str, ext: &str) -> Value {
    json!({"tool": tool, "bound_task": {"capability": capability, "external_id": ext}})
}

/// A world with a subject `sam` owning the running `echo` task `Eng-1`, ann flagged as an integration user, and (as `grants` says)
/// `invoke task_call:echo` on ann and in the ceiling.
async fn bound_world(
    grants: (bool, bool),
    limits: Option<kubeclaw_coordinator::turn::control::AgentRunLimits>,
) -> (W, PrincipalId, Uuid) {
    let w = world_limits(vec![], FULL, true, true, |s| s, limits).await;
    let sam = insert_user(&w.pool, "sam").await;
    let task = engagement(&w, sam.0, "echo", "Eng-1", None).await;
    set_integration(&w, w.ann, true).await;
    grant_task_call(&w, w.ann, "echo", grants.0, grants.1).await;
    (w, sam, task)
}

#[tokio::test]
async fn a_bound_call_needs_the_task_call_grant() {
    let _s = SERIAL.lock().await;
    let (w, _, _) = bound_world((false, false), None).await;
    let before = rows(&w).await;
    let quota = count(&w.pool, "SELECT count(*) FROM quota_bucket").await;
    let r = call(
        &w,
        &w.ann_token.clone(),
        bound("plain", "echo", "Eng-1"),
        None,
    )
    .await;
    assert_eq!(
        (r.status, r.code()),
        (403, Some("task_not_permitted")),
        "{}",
        r.body
    );
    assert_eq!(
        audit(&w, "task_call:echo", "deny").await,
        1,
        "the decision is audited"
    );
    // Without the grant a task that does not exist gets the same answer: the refusal tells nothing about the task.
    let unknown = call(
        &w,
        &w.ann_token.clone(),
        bound("plain", "echo", "No-such-1"),
        None,
    )
    .await;
    assert_eq!(
        (unknown.status, unknown.body.clone()),
        (r.status, r.body.clone()),
        "identical for an existing and a missing task"
    );
    assert_eq!(audit(&w, "task_call:echo", "deny").await, 2);
    // Granted to the user but not in the channel's ceiling: the same refusal.
    grant_task_call(&w, w.ann, "echo", true, false).await;
    let r = call(
        &w,
        &w.ann_token.clone(),
        bound("plain", "echo", "Eng-1"),
        None,
    )
    .await;
    assert_eq!(
        (r.status, r.code()),
        (403, Some("task_not_permitted")),
        "{}",
        r.body
    );
    assert_eq!(audit(&w, "task_call:echo", "deny").await, 3);
    assert_eq!(rows(&w).await, before, "nothing written");
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM quota_bucket").await,
        quota,
        "nothing spent"
    );
    // Twin: in the ceiling too.
    grant_task_call(&w, w.ann, "echo", false, true).await;
    let r = call(
        &w,
        &w.ann_token.clone(),
        bound("plain", "echo", "Eng-1"),
        None,
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(audit(&w, "task_call:echo", "allow").await, 1);
}

#[tokio::test]
async fn another_users_task_needs_an_integration_user() {
    let _s = SERIAL.lock().await;
    let (w, _, _) = bound_world((true, true), None).await;
    set_integration(&w, w.ann, false).await;
    let before = rows(&w).await;
    let r = call(
        &w,
        &w.ann_token.clone(),
        bound("plain", "echo", "Eng-1"),
        None,
    )
    .await;
    assert_eq!(
        (r.status, r.code()),
        (403, Some("task_not_permitted")),
        "{}",
        r.body
    );
    assert_eq!(rows(&w).await, before, "nothing written");
    // Her own task needs no flag.
    engagement(&w, w.ann.0, "echo", "Own-1", None).await;
    let r = call(
        &w,
        &w.ann_token.clone(),
        bound("plain", "echo", "Own-1"),
        None,
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);
    assert_eq!(r.body["subject"], json!({"id": w.ann.0}));
    // Twin: flagged, another user's task.
    set_integration(&w, w.ann, true).await;
    let r = call(
        &w,
        &w.ann_token.clone(),
        bound("plain", "echo", "Eng-1"),
        None,
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);
}

#[tokio::test]
async fn a_missing_or_ended_task_is_one_404() {
    let _s = SERIAL.lock().await;
    let (w, sam, _) = bound_world((true, true), None).await;
    let cancelled = engagement(&w, sam.0, "echo", "Gone-1", None).await;
    kubeclaw_store::task::cancel_task_as(
        &w.pool,
        kubeclaw_store::task::TaskId(cancelled),
        sam,
        "test",
    )
    .await
    .unwrap();
    engagement(&w, sam.0, "other", "Other-1", None).await;
    let job = engagement(&w, sam.0, "echo", "Job-1", None).await;
    sqlx::query("UPDATE task SET source = 'job', external_id = 'job:' || id, external_key = 'job:' || id WHERE id = $1")
        .bind(job)
        .execute(&w.pool)
        .await
        .unwrap();
    engagement(
        &w,
        kubeclaw_store::ANONYMOUS_PRINCIPAL,
        "echo",
        "Anon-1",
        None,
    )
    .await;
    let before = rows(&w).await;
    let mut messages = Vec::new();
    for ext in ["No-such-1", "Gone-1", "Other-1", "Job-1", "Anon-1"] {
        let r = call(
            &w,
            &w.ann_token.clone(),
            bound("plain", "echo", ext),
            Some("k-404"),
        )
        .await;
        assert_eq!(
            (r.status, r.code(), r.body["field"].as_str()),
            (404, Some("not_found"), Some("bound_task")),
            "{ext}: {}",
            r.body
        );
        messages.push(r.body["message"].clone());
    }
    assert!(
        messages.iter().all(|m| *m == messages[0]),
        "one text: {messages:?}"
    );
    assert_eq!(rows(&w).await.0, before.0, "no run");
    assert_eq!(rows(&w).await.1, before.1, "no task");
    // The same key against a running task: the key was not burned.
    let r = call(
        &w,
        &w.ann_token.clone(),
        bound("plain", "echo", "Eng-1"),
        Some("k-404"),
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);
}

#[tokio::test]
async fn a_bound_call_runs_under_the_tasks_scope() {
    let _s = SERIAL.lock().await;
    let (w, sam, _) = bound_world((true, true), None).await;
    let scope = json!({"targets": [{"host": "h0.example.com", "ports": [443]}]});
    let scoped = engagement(&w, sam.0, "echo", "Scoped-1", Some(scope)).await;
    let id = ann_calls(&w, bound("plain", "echo", "Scoped-1")).await;
    execute(&w.deps).await;
    assert_eq!(status_of(&w.pool, id).await, "completed");
    let claims = w.jobs.scopes_for("plain");
    assert!(
        matches!(claims.last(), Some(kubeclaw_broker::ScopeClaim::Scoped { root, .. }) if *root == scoped),
        "{claims:?}"
    );
    // Twin: the same call unbound runs unscoped.
    let id = ann_calls(&w, json!({"tool": "plain"})).await;
    execute(&w.deps).await;
    assert_eq!(status_of(&w.pool, id).await, "completed");
    assert!(matches!(
        w.jobs.scopes_for("plain").last(),
        Some(kubeclaw_broker::ScopeClaim::Unscoped)
    ));
    assert_eq!(*w.llm.requests.lock().unwrap(), 0);
}

async fn exhausted(w: &W, user: PrincipalId, kind: &str) {
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, $2, 0, 1, 0, now())",
    )
    .bind(user.0)
    .bind(kind)
    .execute(&w.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_bound_call_charges_the_subject_not_the_key_user() {
    let _s = SERIAL.lock().await;
    for kind in ["agent_run", "task_create"] {
        // The subject's bucket is empty: the bound call is refused, the key user's own call is not.
        let (w, sam, _) = bound_world((true, true), None).await;
        exhausted(&w, sam, kind).await;
        let r = call(
            &w,
            &w.ann_token.clone(),
            bound("plain", "echo", "Eng-1"),
            None,
        )
        .await;
        assert_eq!(
            (r.status, r.code()),
            (429, Some("quota_exceeded")),
            "{kind}: {}",
            r.body
        );
        assert_eq!(
            call(&w, &w.ann_token.clone(), json!({"tool": "plain"}), None)
                .await
                .status,
            202,
            "{kind}"
        );
        // Twin: the key user's bucket is empty: the bound call goes through (charged to the subject), her own call does not.
        let (w, _, _) = bound_world((true, true), None).await;
        exhausted(&w, w.ann, kind).await;
        assert_eq!(
            call(
                &w,
                &w.ann_token.clone(),
                bound("plain", "echo", "Eng-1"),
                None
            )
            .await
            .status,
            202,
            "{kind}"
        );
        let r = call(&w, &w.ann_token.clone(), json!({"tool": "plain"}), None).await;
        assert_eq!(
            (r.status, r.code()),
            (429, Some("quota_exceeded")),
            "{kind}: {}",
            r.body
        );
    }
}

#[tokio::test]
async fn the_api_cap_counts_a_bound_call_for_its_subject() {
    let _s = SERIAL.lock().await;
    let limits = kubeclaw_coordinator::turn::control::AgentRunLimits {
        api_max_per_principal: 1,
        ..Default::default()
    };
    let (w, _, _) = bound_world((true, true), Some(limits)).await;
    let sue = insert_user(&w.pool, "sue").await;
    engagement(&w, sue.0, "echo", "Sue-1", None).await;
    assert_eq!(
        call(
            &w,
            &w.ann_token.clone(),
            bound("plain", "echo", "Eng-1"),
            None
        )
        .await
        .status,
        202
    );
    let r = call(
        &w,
        &w.ann_token.clone(),
        bound("plain", "echo", "Eng-1"),
        None,
    )
    .await;
    assert_eq!(
        (r.status, r.code()),
        (429, Some("too_many_runs")),
        "{}",
        r.body
    );
    assert_eq!(
        call(
            &w,
            &w.ann_token.clone(),
            bound("plain", "echo", "Sue-1"),
            None
        )
        .await
        .status,
        202,
        "another subject"
    );
    assert_eq!(
        call(&w, &w.ann_token.clone(), json!({"tool": "plain"}), None)
            .await
            .status,
        202,
        "the key user's own cap"
    );
}

/// Parks a bound gated call and returns its id and the pending approval's id and arguments digest.
async fn parked_bound_call(w: &W, ext: &str) -> (Uuid, String, String) {
    let mut body = bound("reg_gated", "echo", ext);
    body["approvals"] = json!(true);
    let id = ann_calls(w, body).await;
    tokio::time::timeout(WAIT, agent_pass(&w.deps))
        .await
        .expect("the agent pass must not hang");
    let parked = tokio::time::timeout(WAIT, async {
        loop {
            let r = get_call(w, &w.ann_token.clone(), id).await;
            if r.body["status"] == "waiting" {
                return r.body;
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .expect("the call never parked");
    let approval = parked["pending_approval_id"].as_str().unwrap().to_string();
    let sha: String =
        sqlx::query_scalar("SELECT arguments_sha256 FROM approval_request WHERE id = $1::uuid")
            .bind(&approval)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    (id, approval, sha)
}

async fn approve(w: &W, approval: &str, sha: &str) {
    let r = send(
        w,
        Some(&w.ann_token.clone()),
        Method::POST,
        &format!("/v1/approvals/{approval}/decision"),
        Some(json!({"decision": "approve", "arguments_sha256": sha})),
        &[],
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn a_bound_call_stops_when_its_task_ends() {
    let _s = SERIAL.lock().await;
    let (w, sam, task) = bound_world((true, true), None).await;
    engagement(&w, sam.0, "echo", "Eng-2", None).await;
    let (stopped, approval, sha) = parked_bound_call(&w, "Eng-1").await;
    let (twin, twin_approval, twin_sha) = parked_bound_call(&w, "Eng-2").await;
    kubeclaw_store::task::cancel_task_as(&w.pool, kubeclaw_store::task::TaskId(task), sam, "test")
        .await
        .unwrap();
    approve(&w, &approval, &sha).await;
    approve(&w, &twin_approval, &twin_sha).await;
    execute(&w.deps).await;
    let ended = get_call(&w, &w.ann_token.clone(), stopped).await.body;
    assert_eq!(ended["status"], "failed", "{ended}");
    assert!(
        ended["result"]
            .as_str()
            .is_some_and(|t| t.contains(kubeclaw_coordinator::task::agent::BOUND_TASK_ENDED_TEXT)),
        "{ended}"
    );
    assert_eq!(
        w.jobs.job_ids_for("reg_gated").len(),
        1,
        "only the twin's Job ran"
    );
    assert_eq!(
        get_call(&w, &w.ann_token.clone(), twin).await.body["status"],
        "completed"
    );
}

#[tokio::test]
async fn a_replay_returns_the_first_call_whatever_task_it_names() {
    let _s = SERIAL.lock().await;
    let (w, sam, _) = bound_world((true, true), None).await;
    engagement(&w, sam.0, "echo", "Eng-2", None).await;
    let first = call(
        &w,
        &w.ann_token.clone(),
        bound("plain", "echo", "Eng-1"),
        Some("k-replay"),
    )
    .await;
    assert_eq!(first.status, 202, "{}", first.body);
    for body in [bound("plain", "echo", "Eng-2"), json!({"tool": "plain"})] {
        let again = call(&w, &w.ann_token.clone(), body, Some("k-replay")).await;
        assert_eq!(again.status, 200, "{}", again.body);
        assert_eq!(again.body["id"], first.body["id"]);
        assert_eq!(again.body["bound_task"]["external_id"], "Eng-1");
    }
}

#[tokio::test]
async fn the_views_name_the_bound_task_and_the_subject() {
    let _s = SERIAL.lock().await;
    let (w, sam, _) = bound_world((true, true), None).await;
    let r = call(
        &w,
        &w.ann_token.clone(),
        bound("plain", "echo", "eng-1"),
        None,
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);
    let want_task = json!({"capability": "echo", "external_id": "Eng-1"});
    assert_eq!(
        (r.body["bound_task"].clone(), r.body["subject"].clone()),
        (want_task.clone(), json!({"id": sam.0}))
    );
    let id: Uuid = r.body["id"].as_str().unwrap().parse().unwrap();
    let got = get_call(&w, &w.ann_token.clone(), id).await.body;
    assert_eq!(
        (got["bound_task"].clone(), got["subject"].clone()),
        (want_task.clone(), json!({"id": sam.0}))
    );
    assert!(
        !got.to_string().contains("\"sam\""),
        "never the subject's username: {got}"
    );
    let list = send(
        &w,
        Some(&w.ann_token.clone()),
        Method::GET,
        "/v1/tool-calls",
        None,
        &[],
    )
    .await
    .body;
    let item = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == id.to_string())
        .unwrap()
        .clone();
    assert_eq!(
        (item["bound_task"].clone(), item["subject"].clone()),
        (want_task, json!({"id": sam.0}))
    );
    let subject: Option<Uuid> =
        sqlx::query_scalar("SELECT subject_principal FROM agent_run WHERE id = $1")
            .bind(id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(subject, Some(sam.0));
    let audit_row: String = sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE resource = $1 AND reason LIKE 'task created%'",
    )
    .bind(format!("task:{id}"))
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(
        audit_row.starts_with("task created (bound to task ")
            && audit_row.contains(&format!("subject {}", sam.0)),
        "{audit_row}"
    );
}

#[tokio::test]
async fn a_running_bound_call_is_stopped_when_its_task_ends() {
    let _s = SERIAL.lock().await;
    let (w, sam, task) = bound_world((true, true), None).await;
    let id = ann_calls(&w, bound("slow", "echo", "Eng-1")).await;
    tokio::time::timeout(WAIT, agent_pass(&w.deps))
        .await
        .expect("the agent pass must not hang");
    // The Job is in flight (held for SLOW_HOLD): the watcher, not the start check, must see the task end.
    tokio::time::timeout(WAIT, async {
        while w.jobs.job_ids_for("slow").is_empty() {
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .expect("the Job never started");
    kubeclaw_store::task::cancel_task_as(&w.pool, kubeclaw_store::task::TaskId(task), sam, "test")
        .await
        .unwrap();
    let started = std::time::Instant::now();
    tokio::time::timeout(WAIT, w.deps.background.wait_agents_idle())
        .await
        .expect("the run stops");
    assert!(
        started.elapsed() < SLOW_HOLD,
        "stopped by the watcher, not by the Job's end"
    );
    let ended = get_call(&w, &w.ann_token.clone(), id).await.body;
    assert_eq!(ended["status"], "failed", "{ended}");
    assert!(
        ended["result"]
            .as_str()
            .is_some_and(|t| t.contains(kubeclaw_coordinator::task::agent::BOUND_TASK_ENDED_TEXT)),
        "{ended}"
    );
}
