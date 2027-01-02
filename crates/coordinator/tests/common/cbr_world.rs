//! The background-run test harness shared by `capability_background_runs` and the approval tests that reuse its world.

use super as common;
use super::{grant_both, rich_deps, running_task, task_world, RecordingSink};
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::agent_pass;
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::turn::agent::capability_bg::{
    BackgroundRunOutcome, BackgroundRunRequest,
};
use kubeclaw_coordinator::turn::agent::launcher::{AgentLauncher, TurnAgentLauncher};
use kubeclaw_coordinator::turn::control::{AgentRunLimits, TurnControl};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile};
use kubeclaw_store::agent_run::ChildRun;
use kubeclaw_store::conversation::ConversationId;
use kubeclaw_store::task::TaskRow;
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

pub const WAIT: Duration = Duration::from_secs(30);
/// How long a start waits for its principal's start lock in these tests (production: 10 s).
pub const START_WAIT: Duration = Duration::from_millis(600);

// ------------------------------------------------------------------------------------------------ the harness

/// alice, her conversation `c1` on `chan-1`, capability `echo` (`uses {"tasks":true,"agents":["general"]}`) with a RUNNING task
/// (`parent`), the profile `general`, and the grants a run needs (user and channel). `llm` answers every model request in order.
pub struct W {
    pub pool: PgPool,
    pub deps: Arc<TurnDeps>,
    pub launcher: Arc<TurnAgentLauncher>,
    pub llm: Arc<FakeLlm>,
    /// Holds model requests from a chosen number on (see [`Opts::hold_from`]); open by default.
    pub gate: Arc<Gate>,
    /// The capability client of `deps`: what the hooks and capability tools were called with.
    pub cap: Arc<FakeCapability>,
    /// The tool runner of `deps` (it records what each tool was called with).
    pub jobs: Arc<FakeJobRunner>,
    pub sink: Arc<RecordingSink>,
    pub alice: PrincipalId,
    pub conv: ConversationId,
    pub parent: TaskRow,
    pub _g: kubeclaw_test_support::Guard,
}

pub fn reply(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}

pub fn general() -> AgentProfile {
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
    world_opts(Opts {
        events: replies.into_iter().map(reply).collect(),
        limits,
        ..Opts::default()
    })
    .await
}

/// What a world is built from. `events` are the scripted model answers in request order (parent follow-ups and runs share them).
#[derive(Default)]
pub struct Opts {
    pub events: Vec<Vec<StreamEvent>>,
    pub limits: Option<AgentRunLimits>,
    /// The capability client (no tools and no answers when `None`).
    pub cap: Option<FakeCapability>,
    /// How often a run's watcher reads its task row (the production default when `None`).
    pub poll: Option<Duration>,
    /// Model requests number `n` and later wait until [`Gate::release`] (`0`: none waits). The request is recorded first.
    pub hold_from: usize,
    /// Switches `kubeclaw/sandbox_exec` on in the deployment (`TurnControl::with_sandbox_exec`).
    pub sandbox_exec: bool,
    /// Switches warm sandboxes on with these settings (`TurnControl::with_sandbox_warm`).
    pub sandbox_warm: Option<kubeclaw_coordinator::turn::control::SandboxWarm>,
    /// Replaces the capability client of the deployment (`cap` stays the world's unused fake).
    pub client: Option<Arc<dyn kubeclaw_coordinator::CapabilityClient>>,
    /// Sets the operator ceiling of a per-tool call timeout (`TurnControl::with_capability_tool_timeout_max`).
    pub tool_timeout_max: Option<Duration>,
    /// Replaces the tool runner of the deployment (`plain_jobs` when `None`).
    pub jobs: Option<Arc<FakeJobRunner>>,
    /// The deployment's cap on running background Jobs (`BackgroundConfig.max_jobs`).
    pub max_jobs: Option<i64>,
    /// Installs these tool output rules (`TurnControl::with_output_rules`).
    pub output_rules: Option<Arc<kubeclaw_coordinator::output_rules::OutputRules>>,
    /// Switches the per-task network policy gate on or off with these ranges (`TurnControl::with_task_network_policies`).
    pub task_network_policies: Option<kubeclaw_coordinator::turn::control::TaskNetworkPolicies>,
    /// Wraps the model as the coordinator does for direct tool calls (`DirectCallProvider`): `POST /v1/tool-calls` runs answer in process.
    pub direct: bool,
}

/// Holds model requests from number `hold_from` on; counts every request.
pub struct Gate {
    hold_from: AtomicUsize,
    entered: AtomicUsize,
    changed: tokio::sync::Notify,
}

impl Gate {
    /// Lets every held and later request through.
    pub fn release(&self) {
        self.hold_from.store(0, Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    /// Holds the model requests number `from` and later (`0`: none), releasing the ones before it.
    pub fn hold_from(&self, from: usize) {
        self.hold_from.store(from, Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    /// Requests that reached the model so far.
    pub fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }

    /// Returns once `n` requests reached the model.
    pub async fn wait_entered(&self, n: usize) {
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.entered() >= n {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("fewer than {n} model requests arrived ({})", self.entered()));
    }
}

/// The scripted model, with the gate in front of its answer.
pub struct HoldLlm {
    inner: Arc<FakeLlm>,
    gate: Arc<Gate>,
}

#[async_trait::async_trait]
impl kubeclaw_coordinator::llm::LlmProvider for HoldLlm {
    async fn complete(
        &self,
        req: kubeclaw_coordinator::llm::CompletionRequest,
    ) -> anyhow::Result<kubeclaw_coordinator::llm::CompletionStream> {
        let answer = self.inner.complete(req).await;
        let n = self.gate.entered.fetch_add(1, Ordering::SeqCst) + 1;
        self.gate.changed.notify_waiters();
        loop {
            let notified = self.gate.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let from = self.gate.hold_from.load(Ordering::SeqCst);
            if from == 0 || n < from {
                break;
            }
            notified.await;
        }
        answer
    }

    fn supports_images(&self) -> bool {
        self.inner.supports_images()
    }
}

/// [`world`] with every option.
pub async fn world_opts(opts: Opts) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true, "agents": ["general"]}), true).await;
    for resource in ["tool:kubeclaw/run_agent", "agent:general"] {
        grant_both(&pool, &t.principal, "chan-1", resource).await;
    }
    agent_profile::put(&pool, &general()).await.unwrap();
    common::insert_tool(&pool, "plain").await;
    grant_both(&pool, &t.principal, "chan-1", "tool:plain").await;
    let llm = Arc::new(FakeLlm::scripted(opts.events));
    let gate = Arc::new(Gate {
        hold_from: AtomicUsize::new(opts.hold_from),
        entered: AtomicUsize::new(0),
        changed: tokio::sync::Notify::new(),
    });
    let held: Arc<dyn kubeclaw_coordinator::llm::LlmProvider> = Arc::new(HoldLlm {
        inner: llm.clone(),
        gate: gate.clone(),
    });
    let sink = Arc::new(RecordingSink::default());
    let cap = Arc::new(
        opts.cap
            .unwrap_or_else(|| FakeCapability::new(vec![], HashMap::new())),
    );
    let client: Arc<dyn kubeclaw_coordinator::CapabilityClient> =
        opts.client.unwrap_or_else(|| cap.clone());
    let held = if opts.direct {
        kubeclaw_coordinator::llm::direct::DirectCallProvider::wrap(held)
    } else {
        held
    };
    let mut deps = rich_deps(pool.clone(), held, client, sink.clone());
    let jobs = opts.jobs.unwrap_or_else(plain_jobs);
    deps.jobs = jobs.clone();
    if opts.limits.is_some()
        || opts.sandbox_exec
        || opts.sandbox_warm.is_some()
        || opts.tool_timeout_max.is_some()
        || opts.output_rules.is_some()
        || opts.task_network_policies.is_some()
    {
        let mut control =
            TurnControl::new(Duration::from_secs(60)).with_sandbox_exec(opts.sandbox_exec);
        if let Some(warm) = opts.sandbox_warm {
            control = control.with_sandbox_warm(warm);
        }
        if let Some(limits) = opts.limits {
            control = control.with_agent_run_limits(limits);
        }
        if let Some(max) = opts.tool_timeout_max {
            control = control.with_capability_tool_timeout_max(max);
        }
        if let Some(policies) = opts.task_network_policies {
            control = control.with_task_network_policies(policies);
        }
        if let Some(rules) = opts.output_rules {
            control = control.with_output_rules(rules);
        }
        deps.turn_control = Arc::new(control);
    }
    if opts.poll.is_some() || opts.max_jobs.is_some() {
        let defaults = BackgroundConfig::default();
        deps.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
            poll_interval: opts.poll.unwrap_or(defaults.poll_interval),
            max_jobs: opts.max_jobs.unwrap_or(defaults.max_jobs),
            ..defaults
        }));
    }
    let deps = Arc::new(deps);
    let launcher = Arc::new(TurnAgentLauncher::new(deps.clone()).with_start_wait(START_WAIT));
    let parent = running_task(&pool, t.principal, "c1", "parent-1").await;
    W {
        pool,
        deps,
        launcher,
        llm,
        gate,
        cap,
        jobs,
        sink,
        alice: t.principal,
        conv: t.conv,
        parent,
        _g: g,
    }
}

/// The tool runner: `plain` answers `ok` and `gated` answers `gated-ok`.
pub fn plain_jobs() -> Arc<FakeJobRunner> {
    let answer = |text: &str| {
        JobResult::Ok(json!({"content": [{"type": "text", "text": text}], "isError": false}))
    };
    Arc::new(FakeJobRunner::new(HashMap::from([
        ("plain".to_string(), answer("ok")),
        ("gated".to_string(), answer("gated-ok")),
    ])))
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
        approvals: false,
        max_nested_calls: 100,
        target_scope: None,
        scope_required: false,
        max_iterations: None,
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
pub async fn run_pending(w: &W) {
    tokio::time::timeout(WAIT, agent_pass(&w.deps))
        .await
        .expect("the agent pass must not hang");
    tokio::time::timeout(WAIT, w.deps.background.wait_agents_idle())
        .await
        .expect("the runs drain");
}

pub async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// Answers with `body` as the result, carrying the REQUEST'S OWN id (the client rejects a canned id).
pub struct EchoId(pub serde_json::Value);
impl wiremock::Respond for EchoId {
    fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
        let id = serde_json::from_slice::<serde_json::Value>(&req.body)
            .map(|v| v["id"].clone())
            .unwrap_or_default();
        wiremock::ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": id, "result": self.0}))
    }
}

pub fn started(outcome: BackgroundRunOutcome) -> Box<ChildRun> {
    match outcome {
        BackgroundRunOutcome::Started(run) => run,
        other => panic!("expected Started, got {other:?}"),
    }
}

pub async fn bucket(w: &W, kind: &str, tokens: i32) {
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

pub async fn agent_tasks(pool: &PgPool) -> i64 {
    count(pool, "SELECT count(*) FROM task WHERE source = 'agent'").await
}

pub async fn run_rows(pool: &PgPool) -> i64 {
    count(pool, "SELECT count(*) FROM agent_run").await
}

/// The HTTP part of a world: the gateway over the SAME pool, deps, live turns and launcher as `W`, served on a loopback port. Built by
/// [`serve`] (a separate value, so the tests above stay untouched by it).
pub struct Http {
    pub state: Arc<GatewayState>,
    pub ring: KeyRing,
    pub base: String,
}

pub fn gateway_config() -> GatewayConfig {
    GatewayConfig {
        run_scope: Default::default(),
        max_pre_auth: kubeclaw_coordinator::gateway::permits::DEFAULT_MAX_PRE_AUTH,
        pools: kubeclaw_coordinator::gateway::permits::PoolConfig::default(),
        messages_server_tools: vec![],
        max_service_calls_per_minute: 3000,
        allowed_models: vec!["m".into()],
        max_tokens_cap: 100,
        max_nested_calls_per_turn: 32,
        max_nested_calls_per_task: 100,
        max_depth: 3,
        identity_token_max_bytes: 4096,
        embeddings: None,
        chat: None,
    }
}

/// Serves the gateway for `w`; `tune` adjusts the state before it is shared (permits, timeouts), `wired` false leaves the launcher out.
pub async fn serve(w: &W, tune: impl FnOnce(GatewayState) -> GatewayState, wired: bool) -> Http {
    let ring = KeyRing::generate("k1");
    let state = GatewayState::try_new(
        w.pool.clone(),
        w.deps.policy.clone(),
        Some(ring.clone()),
        w.deps.live_turns.clone(),
        gateway_config(),
        "http://127.0.0.1:9",
    )
    .expect("gateway state");
    let state = tune(state);
    if wired {
        let launcher: Arc<dyn AgentLauncher> = w.launcher.clone();
        state.set_agents(Arc::downgrade(&launcher)).unwrap();
    }
    let state = Arc::new(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Http {
        state,
        ring,
        base: format!("http://{addr}"),
    }
}

impl Http {
    /// The Task delegation of `w.parent`.
    pub fn token(&self, w: &W) -> String {
        common::task_token(&self.ring, &w.parent, "echo", 0)
    }

    pub async fn post_raw(
        &self,
        token: &str,
        key: Option<&str>,
        body: String,
    ) -> (u16, serde_json::Value) {
        let mut req = reqwest::Client::new()
            .post(format!("{}/v1/agent-runs", self.base))
            .header("x-kubeclaw-delegation", token)
            .header("content-type", "application/json");
        if let Some(k) = key {
            req = req.header("idempotency-key", k);
        }
        let resp = req.body(body).send().await.unwrap();
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or(serde_json::Value::Null))
    }

    pub async fn post(
        &self,
        token: &str,
        key: Option<&str>,
        body: &serde_json::Value,
    ) -> (u16, serde_json::Value) {
        self.post_raw(token, key, body.to_string()).await
    }

    /// [`Http::start`] answering the whole response (headers included).
    pub async fn start_raw(&self, w: &W, key: Option<&str>) -> reqwest::Response {
        let mut req = reqwest::Client::new()
            .post(format!("{}/v1/agent-runs", self.base))
            .header("x-kubeclaw-delegation", self.token(w))
            .header("content-type", "application/json");
        if let Some(k) = key {
            req = req.header("idempotency-key", k);
        }
        req.body(bg_body().to_string()).send().await.unwrap()
    }

    /// A background start of profile `general` with the parent's Task token.
    pub async fn start(&self, w: &W, key: Option<&str>) -> (u16, serde_json::Value) {
        self.post(&self.token(w), key, &bg_body()).await
    }
}

pub fn bg_body() -> serde_json::Value {
    json!({"profile": "general", "task": "scan", "background": true})
}

/// The message's code (the text before the first `:`).
pub fn code(v: &serde_json::Value) -> String {
    v["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .to_string()
}

pub async fn http_world() -> (W, Http) {
    let w = world(vec![]).await;
    let h = serve(&w, |s| s, true).await;
    (w, h)
}

/// `(resource, reason)` of every deny row of `principal`.
pub async fn denies(w: &W) -> Vec<(String, String)> {
    sqlx::query_as("SELECT resource, reason FROM authz_audit WHERE principal = $1 AND verdict = 'deny' ORDER BY id")
        .bind(w.alice.0)
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

pub async fn revoke(w: &W, subject_kind: &str, resource: &str) {
    sqlx::query(
        "DELETE FROM role_permission WHERE resource = $1 AND role_id IN (SELECT role_id FROM role_binding WHERE subject_kind = $2)",
    )
    .bind(resource)
    .bind(subject_kind)
    .execute(&w.pool)
    .await
    .unwrap();
}

pub async fn set_uses(w: &W, uses: serde_json::Value) {
    sqlx::query("UPDATE capability_manifest SET uses = $1 WHERE name = 'echo'")
        .bind(uses)
        .execute(&w.pool)
        .await
        .unwrap();
}

/// A live Turn-mode token of alice's conversation (registered with the gateway's live turns) with `via`.
pub async fn turn_token(w: &W, h: &Http, via: &str, agent_run: Option<Uuid>) -> String {
    let ctx = common::turn_ctx(&w.pool, w.alice, "chan-1", "c1").await;
    let guard = w
        .deps
        .live_turns
        .register(&ctx.turn_id.0, ctx.principal, 0, 4)
        .unwrap();
    std::mem::forget(guard);
    let mut claims = DelegationClaims {
        tree: None,
        cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: agent_run.map(|r| r.to_string()),
        guard_hops: None,
        sub: w.alice.0.to_string(),
        via: via.into(),
        mode: DelegationMode::Turn,
        turn_id: Some(ctx.turn_id.0.clone()),
        channel_instance: Some("chan-1".into()),
        conversation_ref: Some("c1".into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    super::bind_call(&w.deps.live_turns, &mut claims);
    h.ring
        .mint_delegation(&claims, Duration::from_secs(120))
        .unwrap()
}

pub type Reply = (u16, reqwest::header::HeaderMap, serde_json::Value);

/// One request of `method` to `path` (with its query) carrying `token`.
pub async fn call(h: &Http, method: &str, path: &str, token: &str, body: Option<&str>) -> Reply {
    call_at(&h.base, method, path, token, body).await
}

pub async fn call_at(
    base: &str,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&str>,
) -> Reply {
    let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
    let mut req = reqwest::Client::new()
        .request(method, format!("{base}{path}"))
        .header("x-kubeclaw-delegation", token);
    if let Some(b) = body {
        req = req
            .header("content-type", "application/json")
            .body(b.to_string());
    }
    let resp = req.send().await.unwrap();
    let (status, headers) = (resp.status().as_u16(), resp.headers().clone());
    (
        status,
        headers,
        resp.json().await.unwrap_or(serde_json::Value::Null),
    )
}

pub async fn call_post(h: &Http, token: &str, body: &str) -> Reply {
    call(h, "POST", "/v1/agent-runs", token, Some(body)).await
}

pub async fn get_run(w: &W, h: &Http, path: &str) -> Reply {
    call(h, "GET", path, &h.token(w), None).await
}

pub fn run_path(id: Uuid) -> String {
    format!("/v1/agent-runs/{id}")
}

/// A GET with `wait` running in the background, as the join handle of its reply.
pub fn spawn_get(
    h: &Http,
    token: String,
    path: String,
) -> tokio::task::JoinHandle<(Reply, Duration)> {
    let base = h.base.clone();
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        (
            call_at(&base, "GET", &path, &token, None).await,
            started.elapsed(),
        )
    })
}

/// Polls until `n` long-polls are open at the gateway (the request has reached its wait), never a fixed sleep.
pub async fn wait_waiters(h: &Http, n: usize) {
    tokio::time::timeout(WAIT, async {
        while h.state.agent_run_waiters_open() != n {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "waiters open stayed at {}, not {n}",
            h.state.agent_run_waiters_open()
        )
    });
}

// ------------------------------------------------------------------------------------------------ approvals

/// The `uses.agents` entry of `general` for `approvals` (the object form only when the opt-in is on: an object that says nothing is
/// invalid).
pub fn agents_uses(approvals: bool) -> serde_json::Value {
    let entry = if approvals {
        json!({"profile": "general", "approvals": true})
    } else {
        json!("general")
    };
    json!({"tasks": true, "agents": [entry]})
}

/// `W` and `Http` with the approval opt-in: the gated tool `gated` (`requires_approval`) granted to alice on `chan-1`, `uses.agents`
/// naming `general` with `approvals`, and the admin API (alice logged in) served over the SAME `TurnControl` as the runs.
pub struct ApprovalsWorld {
    pub w: W,
    pub h: Http,
    pub addr: std::net::SocketAddr,
    pub alice_token: String,
    pub http: reqwest::Client,
}

/// A gated tool `gated` the user may call.
pub async fn seed_gated(w: &W) {
    common::insert_tool(&w.pool, "gated").await;
    sqlx::query("UPDATE tool_manifest SET requires_approval = true WHERE name = 'gated'")
        .execute(&w.pool)
        .await
        .unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", "tool:gated").await;
}

pub async fn approvals_world(opts: Opts, approvals: bool) -> ApprovalsWorld {
    let w = world_opts(opts).await;
    seed_gated(&w).await;
    set_uses(&w, agents_uses(approvals)).await;
    let h = serve(&w, |s| s, true).await;
    let addr =
        common::spawn_admin_server_with_turns(w.pool.clone(), w.deps.turn_control.clone()).await;
    common::approvals_world::seed_password(&w.pool, w.alice).await;
    let alice_token = common::http_login(addr, "alice", common::approvals_world::PASSWORD).await;
    ApprovalsWorld {
        w,
        h,
        addr,
        alice_token,
        http: reqwest::Client::new(),
    }
}
