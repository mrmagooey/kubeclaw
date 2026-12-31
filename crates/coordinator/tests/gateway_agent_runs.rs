//! Task 4 of docs/plans/2026-11-23-v2-gateway-agent-runs.md (spec G1, G4, G7): `POST /v1/agent-runs` end to end over HTTP, with the
//! real policy engine and the real launcher over a fake model. Every refusal test has an accepted twin that differs only in the
//! property under test.

mod common;

use common::{grant_both, grant_role, insert_channel, insert_tool, insert_user, rich_deps, seed_capability_with_uses, seed_service_principal, turn_ctx, RecordingSink};
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::agent::launcher::{AgentLauncher, AgentRunOutcome, AgentRunRequest, AgentRunResult};
use kubeclaw_coordinator::turn::control::{AgentRunLimits, TurnControl};
use kubeclaw_coordinator::turn::live::{LiveTurnGuard, LiveTurns};
use kubeclaw_coordinator::turn::TurnContext;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const CHAN: &str = "chan-a";
const CONV: &str = "thread-1";
const VIA: &str = "capability:echo";
const NESTED: &str = "subagent runs cannot start subagent runs";
const EXPIRES_SOON: &str = "the delegation expires too soon to start a subagent run";
const SLOT_TEXT: &str = "subagent limit reached for this turn";
const ALL: [&str; 2] = ["tool:kubeclaw/run_agent", "agent:general"];
const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];

fn text_turn(t: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }]
}

struct Opts {
    /// Resources granted to the user (`ALL` unless a test removes one).
    user: Vec<&'static str>,
    /// Resources granted to the channel instance's ceiling.
    channel: Vec<&'static str>,
    /// The `uses` of capability `echo`.
    uses: Value,
    llm: Vec<Vec<StreamEvent>>,
    max_per_turn: u32,
    max_nested: u32,
    launcher: Option<Arc<dyn AgentLauncher>>,
    max_in_flight: Option<usize>,
    /// No launcher is wired at all.
    unwired: bool,
    /// The run's model calls `http_get`, whose Job never answers (an inner tool the run sits in).
    hold_tool: bool,
    body_read_timeout: Option<Duration>,
    /// `(total, per capability)` agent-run permits instead of the production 8 and 4.
    permits: Option<(usize, usize)>,
    /// Tools capability `echo` lists (granted to the user and the channel as `capability:echo` when non-empty).
    tools: Vec<kubeclaw_coordinator::McpTool>,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            user: ALL.to_vec(),
            channel: ALL.to_vec(),
            uses: json!({"agents": ["general"]}),
            llm: vec![],
            max_per_turn: 8,
            max_nested: 32,
            launcher: None,
            max_in_flight: None,
            unwired: false,
            hold_tool: false,
            body_read_timeout: None,
            permits: None,
            tools: vec![],
        }
    }
}

struct W {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    live: Arc<LiveTurns>,
    jobs: Option<Arc<FakeJobRunner>>,
    llm: Arc<FakeLlm>,
    principal: PrincipalId,
    ctx: TurnContext,
    _turn: LiveTurnGuard,
    _launcher: Option<Arc<kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher>>,
    _held: Option<Arc<dyn AgentLauncher>>,
    _g: kubeclaw_test_support::Guard,
}

async fn world(o: Opts) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, CHAN).await;
    for r in &o.user {
        grant_role(&pool, "user", &principal.0.to_string(), "invoke", r).await;
    }
    for r in &o.channel {
        grant_role(&pool, "channel_instance", CHAN, "invoke", r).await;
    }
    seed_capability_with_uses(&pool, "echo", "http://echo.test/mcp", o.uses.clone()).await;
    if !o.tools.is_empty() {
        grant_both(&pool, &principal, CHAN, "capability:echo").await;
    }
    if o.hold_tool {
        insert_tool(&pool, "http_get").await;
        grant_both(&pool, &principal, CHAN, "tool:http_get").await;
    }
    let jobs = Arc::new(if o.hold_tool {
        FakeJobRunner::new(HashMap::from([(
            "http_get".to_string(),
            JobResult::Ok(json!({"content": [{"type": "text", "text": "PAGE"}], "isError": false})),
        )]))
        .with_hold("http_get", Duration::from_secs(3600))
    } else {
        FakeJobRunner::new(HashMap::new())
    });
    let ring = KeyRing::generate("k1");
    let live = Arc::new(LiveTurns::default());
    let config = GatewayConfig {
        run_scope: Default::default(),
        max_pre_auth: kubeclaw_coordinator::gateway::permits::DEFAULT_MAX_PRE_AUTH,
        pools: kubeclaw_coordinator::gateway::permits::PoolConfig::default(),
        messages_server_tools: vec![],
        max_service_calls_per_minute: 3000,
        allowed_models: vec!["m".into()],
        max_tokens_cap: 100,
        max_nested_calls_per_turn: o.max_nested,
        max_nested_calls_per_task: 256,
        max_depth: 3,
        identity_token_max_bytes: 4096,
        embeddings: None,
        chat: None,
    };
    let mut state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        live.clone(),
        config,
        "http://127.0.0.1:9",
    )
    .expect("gateway state");
    if let Some(n) = o.max_in_flight {
        state = state.with_max_pre_auth(n).with_pools(kubeclaw_coordinator::gateway::permits::PoolConfig::uniform(n));
    }
    if let Some(d) = o.body_read_timeout {
        state = state.with_body_read_timeout(d);
    }
    if let Some((total, per)) = o.permits {
        state = state.with_agent_run_permits(total, per);
    }
    let llm = Arc::new(FakeLlm::scripted(o.llm));
    let (launcher, held) = match o.launcher {
        None if o.unwired => (None, None),
        Some(l) => {
            state.set_agents(Arc::downgrade(&l)).unwrap();
            (None, Some(l))
        }
        None => {
            let mut deps = rich_deps(
                pool.clone(),
                llm.clone(),
                Arc::new(FakeCapability::new(o.tools, HashMap::<String, CallResult>::new())),
                Arc::new(RecordingSink::default()),
            );
            deps.live_turns = live.clone();
            deps.jobs = jobs.clone();
            deps.turn_control =
                Arc::new(TurnControl::new(Duration::from_secs(60)).with_agent_run_limits(AgentRunLimits { max_per_turn: o.max_per_turn, ..AgentRunLimits::default() }));
            (Some(common::wire_launcher(&state, deps)), None)
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let ctx = turn_ctx(&pool, principal, CHAN, CONV).await;
    let turn = live.register(&ctx.turn_id.0, ctx.principal, 0, 4).unwrap();
    W { addr, pool, ring, live, jobs: o.hold_tool.then_some(jobs), llm, principal, ctx, _turn: turn, _launcher: launcher, _held: held, _g: g }
}

impl W {
    /// Turn-mode claims bound to a call opened now on the world's live turn (held for the rest of the test).
    fn claims(&self, via: &str) -> DelegationClaims {
        let mut c = DelegationClaims { tree: None, cid: Some(DelegationClaims::test_turn_cid()),
            agent_run: None,
            guard_hops: None,
            sub: self.principal.0.to_string(),
            via: via.into(),
            mode: DelegationMode::Turn,
            turn_id: Some(self.ctx.turn_id.0.clone()),
            channel_instance: Some(CHAN.into()),
            conversation_ref: Some(CONV.into()),
            depth: 1,
            epoch: None,
            task_id: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        };
        common::bind_call(&self.live, &mut c);
        c
    }

    fn token(&self, claims: &DelegationClaims) -> String {
        self.ring.mint_delegation(claims, Duration::from_secs(120)).unwrap()
    }

    async fn post(&self, token: &str, body: &Value) -> (u16, Value) {
        self.post_raw(token, body.to_string()).await
    }

    async fn post_raw(&self, token: &str, body: String) -> (u16, Value) {
        let resp = reqwest::Client::new()
            .post(format!("http://{}/v1/agent-runs", self.addr))
            .header("x-kubeclaw-delegation", token)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        (status, resp.json::<Value>().await.unwrap_or(Value::Null))
    }

    /// A request for `general` with the ordinary capability token.
    async fn go(&self) -> (u16, Value) {
        self.post(&self.token(&self.claims(VIA)), &go()).await
    }

    async fn runs(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM agent_run").fetch_one(&self.pool).await.unwrap()
    }

    /// `(verdict, reason, via)` of the audit rows on `resource`.
    async fn audit(&self, resource: &str) -> Vec<(String, String, Option<String>)> {
        sqlx::query_as("SELECT verdict, reason, via FROM authz_audit WHERE principal = $1 AND resource = $2 ORDER BY id")
            .bind(self.principal.0)
            .bind(resource)
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    /// Nothing was spent: no run row, the turn's nested budget is untouched and its agent slot is free. Consumes the slot probe, so call it last.
    fn assert_nothing_spent(&self, runs: i64) {
        assert_eq!(runs, 0, "no run row");
        self.assert_budget(0);
        assert!(self.live.consume_agent_slot(&self.ctx.turn_id.0, 1), "the turn's agent slot is free");
    }

    /// The turn's nested-call counter (what `consume_budget` increments) holds exactly `n` units.
    fn assert_budget(&self, n: u32) {
        assert_eq!(self.live.nested_calls(&self.ctx.turn_id.0), Some(n), "the turn's nested-call budget");
    }
}

fn go() -> Value {
    json!({"profile": "general", "task": "go"})
}

fn message(v: &Value) -> String {
    v["error"]["message"].as_str().unwrap_or_default().to_string()
}

fn code(v: &Value) -> String {
    message(v).split(':').next().unwrap_or_default().to_string()
}

#[tokio::test]
async fn happy_path_returns_the_result_block() {
    let w = world(Opts { llm: vec![text_turn("REPORT")], ..Opts::default() }).await;
    let (status, v) = w.go().await;
    assert_eq!(status, 200, "{v}");
    assert_eq!((v["status"].as_str(), v["isError"].as_bool()), (Some("completed"), Some(false)), "{v}");
    let run_id = v["run_id"].as_str().expect("run_id");
    let text = v["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with(&format!("[subagent run {run_id} (profile general) finished: completed;")), "{text}");
    assert!(text.ends_with("\nREPORT"), "{text}");
    let (id, by, via): (Uuid, String, Option<String>) = sqlx::query_as("SELECT id, started_by, started_via FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!((id.to_string(), by.as_str(), via.as_deref()), (run_id.to_string(), "capability", Some(VIA)));
    // The authorizations are audited with the starter.
    let rows = w.audit("tool:kubeclaw/run_agent").await;
    assert!(rows.iter().any(|r| r.0 == "allow" && r.2.as_deref() == Some(VIA)), "{rows:?}");
}

/// The tool names the run's model was offered on its (one) request.
fn offered(w: &W) -> Vec<String> {
    let reqs = w.llm.requests();
    let mut names: Vec<String> = reqs.last().expect("a model request").tools.iter().map(|t| t.name.clone()).collect();
    names.sort();
    names
}

fn echo_tools() -> Vec<kubeclaw_coordinator::McpTool> {
    vec![common::tool("only"), common::tool("other")]
}

#[tokio::test]
async fn foreground_run_of_a_scoped_entry_is_narrowed() {
    let uses = json!({"agents": [{"profile": "general", "tools": ["echo__only"]}]});
    let w = world(Opts { llm: vec![text_turn("REPORT")], uses, tools: echo_tools(), ..Opts::default() }).await;
    let (status, v) = w.go().await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(offered(&w), vec!["echo__only"], "the run's model sees only the ceiling's tool");
}

#[tokio::test]
async fn string_entry_does_not_narrow() {
    let w = world(Opts { llm: vec![text_turn("REPORT")], tools: echo_tools(), ..Opts::default() }).await;
    let (status, v) = w.go().await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(offered(&w), vec!["echo__only", "echo__other"]);
}

#[tokio::test]
async fn identity_comes_from_the_claims_not_the_body() {
    let w = world(Opts { llm: vec![text_turn("REPORT")], ..Opts::default() }).await;
    let other = insert_user(&w.pool, "mallory").await;
    for key in ["sub", "principal", "conversation_ref", "channel_instance", "turn_id", "via"] {
        let mut body = go();
        body[key] = json!(other.0.to_string());
        let (status, v) = w.post(&w.token(&w.claims(VIA)), &body).await;
        assert_eq!((status, code(&v).as_str()), (400, "invalid_request_error"), "{key}: {v}");
    }
    assert_eq!(w.runs().await, 0, "no run was started by a smuggled field");
    let (status, v) = w.go().await;
    assert_eq!(status, 200, "positive control: {v}");
    let owner: Uuid = sqlx::query_scalar("SELECT principal FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!(owner, w.principal.0);
}

#[tokio::test]
async fn only_turn_capability_tokens_start_runs() {
    let w = world(Opts::default()).await;
    // A Service token: the capability's own service principal.
    let svc = seed_service_principal(&w.pool, "echo").await;
    let service = DelegationClaims { tree: None, cid: None,
        agent_run: None,
        guard_hops: None,
        sub: svc.0.to_string(),
        via: VIA.into(),
        mode: DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: Some(0),
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    // A Task token: a running task of `echo`, whose principal is the user.
    let task = common::create_task_row(&w.pool, w.principal, CHAN, CONV, "echo", "ext-1", None).await;
    let task_claims = DelegationClaims { tree: None, cid: None,
        agent_run: None,
        guard_hops: None,
        sub: w.principal.0.to_string(),
        via: VIA.into(),
        mode: DelegationMode::Task,
        turn_id: None,
        channel_instance: Some(CHAN.into()),
        conversation_ref: Some(CONV.into()),
        depth: 1,
        epoch: Some(0),
        task_id: Some(task.id.0.to_string()),
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    // A tool Job's Turn-mode token.
    let tool = w.claims("tool:http_get");
    let mut expected = std::collections::HashMap::new();
    for (what, claims, principal) in [("service", service, svc), ("task", task_claims, w.principal), ("tool via", tool, w.principal)] {
        *expected.entry(principal.0).or_insert(0usize) += 1;
        let (status, v) = w.post(&w.token(&claims), &go()).await;
        assert_eq!((status, code(&v).as_str()), (403, "wrong_kind"), "{what}: {v}");
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT verdict, reason FROM authz_audit WHERE principal = $1 AND resource = 'agent-runs'").bind(principal.0).fetch_all(&w.pool).await.unwrap();
        assert_eq!(rows, vec![("deny".to_string(), "wrong_kind".to_string()); expected[&principal.0]], "{what}: the refusal is audited");
    }
    w.assert_nothing_spent(w.runs().await);
}

#[tokio::test]
async fn a_turn_capability_token_is_accepted() {
    // The twin of `only_turn_capability_tokens_start_runs`: the same request with a Turn-mode capability token starts a run.
    let w = world(Opts { llm: vec![text_turn("OK")], ..Opts::default() }).await;
    assert_eq!(w.go().await.0, 200);
    assert_eq!(w.runs().await, 1);
}

#[tokio::test]
async fn undeclared_profile_is_not_declared() {
    let w = world(Opts { uses: json!({"agents": ["other"]}), ..Opts::default() }).await;
    let (status, v) = w.go().await;
    assert_eq!((status, code(&v).as_str()), (403, "not_declared"), "{v}");
    assert_eq!(w.audit("agent:general").await, vec![("deny".to_string(), "not_declared".to_string(), Some(VIA.to_string()))]);
    // No agents at all is the same refusal.
    sqlx::query("UPDATE capability_manifest SET uses = '{}'::jsonb WHERE name = 'echo'").execute(&w.pool).await.unwrap();
    let (status, v) = w.go().await;
    assert_eq!((status, code(&v).as_str()), (403, "not_declared"), "{v}");
    // Declared before anything is spent on a run: no row, no slot.
    assert_eq!(w.runs().await, 0);
    assert!(w.live.consume_agent_slot(&w.ctx.turn_id.0, 1), "the slot is free");
}

#[tokio::test]
async fn delegation_denied_by_the_ceiling_is_denied_for_capabilities() {
    // The user holds `agent:general` and `tool:kubeclaw/run_agent`, but the channel's ceiling lacks the tool: the model path would be
    // refused, so the capability path is too, although `agent:general` is allowed on both sides.
    let w = world(Opts { channel: vec!["agent:general"], llm: vec![text_turn("never")], ..Opts::default() }).await;
    let (status, v) = w.go().await;
    assert_eq!(status, 403, "{v}");
    assert_eq!(v["error"]["type"], "permission_error");
    assert!(!message(&v).is_empty());
    let rows = w.audit("tool:kubeclaw/run_agent").await;
    assert!(rows.iter().any(|r| r.0 == "deny" && r.2.as_deref() == Some(VIA)), "an audited deny row: {rows:?}");
    assert_eq!(w.runs().await, 0, "no run started");
    assert!(w.live.consume_agent_slot(&w.ctx.turn_id.0, 1), "the slot is free");
    w.assert_budget(0);
    // The launcher's admission wrote the deny row; the handler wrote no second one.
    assert_eq!(rows.iter().filter(|r| r.0 == "deny" && r.2.as_deref() == Some(VIA)).count(), 1, "one deny row with via: {rows:?}");
    assert!(w.audit("agent:general").await.iter().all(|r| r.1 != "not_permitted"), "no duplicate not_permitted row");
}

#[tokio::test]
async fn delegation_denied_for_the_user_is_denied_for_capabilities() {
    // The twin: the user lacks `tool:kubeclaw/run_agent` (the channel allows it). And a control: the ceiling lacking only the PROFILE is
    // refused too, so the test above is about the tool key and not about any denial.
    let w = world(Opts { user: vec!["agent:general"], ..Opts::default() }).await;
    let (status, v) = w.go().await;
    assert_eq!(status, 403, "{v}");
    let rows = w.audit("tool:kubeclaw/run_agent").await;
    assert!(rows.iter().any(|r| r.0 == "deny" && r.2.as_deref() == Some(VIA)), "{rows:?}");
    assert_eq!(rows.iter().filter(|r| r.0 == "deny" && r.2.as_deref() == Some(VIA)).count(), 1, "one deny row with via: {rows:?}");
    assert!(w.audit("agent:general").await.iter().all(|r| r.1 != "not_permitted"), "no duplicate not_permitted row");
    assert_eq!(w.runs().await, 0);
    w.assert_budget(0);
    let w = world(Opts { channel: vec!["tool:kubeclaw/run_agent"], ..Opts::default() }).await;
    let (status, v) = w.go().await;
    assert_eq!(status, 403, "{v}");
    let rows = w.audit("agent:general").await;
    assert!(rows.iter().any(|r| r.0 == "deny" && r.2.as_deref() == Some(VIA)), "{rows:?}");
    assert_eq!(rows.iter().filter(|r| r.0 == "deny" && r.2.as_deref() == Some(VIA)).count(), 1, "one deny row with via, no second not_permitted: {rows:?}");
    assert!(rows.iter().all(|r| r.1 != "not_permitted"), "{rows:?}");
    w.assert_budget(0);
}

#[tokio::test]
async fn runs_cannot_start_runs() {
    let w = world(Opts { llm: vec![text_turn("OK")], ..Opts::default() }).await;
    let mut claims = w.claims(VIA);
    claims.agent_run = Some(Uuid::new_v4().to_string());
    let (status, v) = w.post(&w.token(&claims), &go()).await;
    assert_eq!(status, 403, "{v}");
    assert_eq!(v["error"]["type"], "permission_error");
    assert_eq!(message(&v), NESTED);
    let rows: Vec<(String, Option<Uuid>)> =
        sqlx::query_as("SELECT verdict, agent_run_id FROM authz_audit WHERE principal = $1 AND resource = 'agent-runs'").bind(w.principal.0).fetch_all(&w.pool).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, "deny");
    assert_eq!(rows[0].1.map(|u| u.to_string()), claims.agent_run, "the audit row carries the run's lineage");
    w.assert_nothing_spent(w.runs().await);
    // The twin: without `agent_run` the same request runs.
    let (status, v) = w.post(&w.token(&w.claims(VIA)), &go()).await;
    assert_eq!(status, 200, "{v}");
}

/// Nested subagent runs (docs/specs/2026-11-24-v2-nested-agent-runs.md N8): the gateway refusal is unchanged. A nested child's inner calls
/// mint a token with the CHILD's run id (and a deeper delegation depth); it is refused exactly like a top-level run's.
#[tokio::test]
async fn a_nested_childs_token_cannot_start_runs_either() {
    let w = world(Opts { llm: vec![text_turn("OK")], ..Opts::default() }).await;
    for depth in [1u8, 2] {
        let mut claims = w.claims(VIA);
        claims.depth = depth;
        claims.agent_run = Some(Uuid::new_v4().to_string());
        let (status, v) = w.post(&w.token(&claims), &go()).await;
        assert_eq!((status, message(&v).as_str()), (403, NESTED), "depth {depth}: {v}");
        assert_eq!(v["error"]["type"], "permission_error");
    }
    let rows: Vec<(String, Option<Uuid>)> =
        sqlx::query_as("SELECT verdict, agent_run_id FROM authz_audit WHERE principal = $1 AND resource = 'agent-runs'").bind(w.principal.0).fetch_all(&w.pool).await.unwrap();
    assert_eq!(rows.len(), 1, "D9: the two refusals share one key (code, via, principal, resource), so one row: {rows:?}");
    assert!(rows.iter().all(|r| r.0 == "deny" && r.1.is_some()), "{rows:?}");
    w.assert_nothing_spent(w.runs().await);
    let (status, v) = w.post(&w.token(&w.claims(VIA)), &go()).await;
    assert_eq!(status, 200, "twin without agent_run: {v}");
}

#[tokio::test]
async fn short_window_is_refused() {
    let w = world(Opts { llm: vec![text_turn("OK")], ..Opts::default() }).await;
    // 20 s of life minus the 15 s margin leaves 5 s: under the 10 s floor.
    let short = w.ring.mint_delegation(&w.claims(VIA), Duration::from_secs(20)).unwrap();
    let (status, v) = w.post(&short, &go()).await;
    assert_eq!(status, 403, "{v}");
    assert_eq!(v["error"]["type"], "permission_error");
    assert_eq!(message(&v), EXPIRES_SOON, "{v}");
    assert_eq!(w.runs().await, 0, "no run row");
    assert!(w.live.consume_agent_slot(&w.ctx.turn_id.0, 1), "the slot is free");
    w.assert_budget(0);
    let rows = w.audit("agent:general").await;
    assert_eq!(rows, vec![("deny".to_string(), "not_permitted".to_string(), Some(VIA.to_string()))], "audited once");
}

#[tokio::test]
async fn a_long_enough_window_is_accepted() {
    let w = world(Opts { llm: vec![text_turn("OK")], ..Opts::default() }).await;
    let ok = w.ring.mint_delegation(&w.claims(VIA), Duration::from_secs(60)).unwrap();
    assert_eq!(w.post(&ok, &go()).await.0, 200);
}

#[tokio::test]
async fn slot_is_shared_and_atomic() {
    let w = world(Opts { max_per_turn: 1, llm: vec![text_turn("ONE")], ..Opts::default() }).await;
    let token = w.token(&w.claims(VIA));
    let body = go();
    // A barrier releases the four requests together, so they overlap inside admission (the slot's check and take are one step).
    let barrier = tokio::sync::Barrier::new(4);
    let results = futures::future::join_all((0..4).map(|_| async {
        barrier.wait().await;
        w.post(&token, &body).await
    }))
    .await;
    let ok = results.iter().filter(|r| r.0 == 200).count();
    assert_eq!(ok, 1, "exactly one run: {results:?}");
    for (status, v) in results.iter().filter(|r| r.0 != 200) {
        assert_eq!(*status, 403, "{v}");
        assert_eq!(message(v), SLOT_TEXT, "{v}");
    }
    assert_eq!(w.runs().await, 1, "one run row");
    // The three refused requests gave their budget unit back; the run keeps its own. All three answered `not_permitted`, and (D9) they share one key, so one row.
    w.assert_budget(1);
    let rows = w.audit("agent:general").await;
    assert_eq!(rows.iter().filter(|r| r.0 == "deny" && r.1 == "not_permitted").count(), 1, "{rows:?}");
}

#[tokio::test]
async fn attachments_need_uses_and_the_read_grant() {
    let handle = "att_aaaaaaaaaaaa";
    let with = json!({"profile": "general", "task": "go", "attachments": [handle]});
    // 1. Not declared: `uses.attachments` is missing.
    let w = world(Opts::default()).await;
    let (status, v) = w.post(&w.token(&w.claims(VIA)), &with).await;
    assert_eq!((status, code(&v).as_str()), (403, "not_declared"), "{v}");
    assert_eq!(w.runs().await, 0);
    // 2. Declared, but the user lacks `tool:kubeclaw/read_attachment`: refused and audited, nothing runs.
    let w = world(Opts { uses: json!({"agents": ["general"], "attachments": true}), ..Opts::default() }).await;
    let (status, v) = w.post(&w.token(&w.claims(VIA)), &with).await;
    assert_eq!((status, message(&v).as_str()), (403, "attachment not available"), "{v}");
    let rows = w.audit("tool:kubeclaw/read_attachment").await;
    assert!(rows.iter().any(|r| r.0 == "deny" && r.2.as_deref() == Some(VIA)), "{rows:?}");
    assert_eq!(w.runs().await, 0);
    // 3. Both: the handle resolves and the run starts.
    let mut both = ALL.to_vec();
    both.push("tool:kubeclaw/read_attachment");
    let w = world(Opts { user: both.clone(), channel: both, uses: json!({"agents": ["general"], "attachments": true}), llm: vec![text_turn("SAW")], ..Opts::default() }).await;
    let sha = "a".repeat(64);
    kubeclaw_store::attachment::insert_blob(&w.pool, CHAN, &sha, "image/png", PNG.len() as i64, PNG).await.unwrap();
    let blocks = json!([{"type": "kubeclaw_attachment", "sha256": sha, "mime": "image/png", "size": PNG.len(), "name": "pic.png"}]);
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&w.pool, CHAN, CONV).await.unwrap();
    kubeclaw_store::conversation::append_user_message_with_attachments(&w.pool, conv, &blocks, CHAN, &[sha], None).await.unwrap();
    let (status, v) = w.post(&w.token(&w.claims(VIA)), &with).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(w.runs().await, 1);
}

#[tokio::test]
async fn body_is_strict() {
    let w = world(Opts { llm: vec![text_turn("OK")], ..Opts::default() }).await;
    let token = w.token(&w.claims(VIA));
    let bad = |label: &'static str, status: u16, body: String| {
        let token = token.clone();
        let w = &w;
        async move {
            let (s, v) = w.post_raw(&token, body).await;
            assert_eq!(s, status, "{label}: {v}");
        }
    };
    bad("unknown key", 400, json!({"profile": "general", "task": "go", "extra": 1}).to_string()).await;
    bad("background-only key", 400, json!({"profile": "general", "task": "go", "deadline_seconds": 30}).to_string()).await;
    bad("duplicate key", 400, r#"{"profile":"general","task":"go","task":"again"}"#.to_string()).await;
    bad("duplicate profile", 400, r#"{"profile":"general","profile":"other","task":"go"}"#.to_string()).await;
    bad("not an object", 400, "[1]".to_string()).await;
    bad("not json", 400, "nope".to_string()).await;
    bad("missing task", 400, json!({"profile": "general"}).to_string()).await;
    bad("empty task", 400, json!({"profile": "general", "task": ""}).to_string()).await;
    bad("task too long", 400, json!({"profile": "general", "task": "x".repeat(16_001)}).to_string()).await;
    bad("bad handle", 400, json!({"profile": "general", "task": "go", "attachments": ["nope"]}).to_string()).await;
    bad("repeated handle", 400, json!({"profile": "general", "task": "go", "attachments": ["att_aaaaaaaaaaaa", "att_aaaaaaaaaaaa"]}).to_string()).await;
    let many: Vec<String> = (0..11).map(|i| format!("att_{i:012x}")).collect();
    bad("too many handles", 400, json!({"profile": "general", "task": "go", "attachments": many}).to_string()).await;
    bad("oversize body", 413, json!({"profile": "general", "task": "x".repeat(70_000)}).to_string()).await;
    assert_eq!(w.runs().await, 0, "nothing ran");
    // The twin: the same shape with valid fields runs, including a task of exactly the limit.
    let (status, v) = w.post(&token, &json!({"profile": "general", "task": "x".repeat(16_000)})).await;
    assert_eq!(status, 200, "{v}");
}

#[tokio::test]
async fn refusals_write_deny_rows() {
    // Budget: one nested-call unit per turn. The first request takes it; the second is refused after admission by the budget, audited.
    let w = world(Opts { max_nested: 1, llm: vec![text_turn("OK")], ..Opts::default() }).await;
    assert_eq!(w.go().await.0, 200);
    let (status, v) = w.go().await;
    assert_eq!((status, code(&v).as_str()), (429, "nested_budget_exceeded"), "{v}");
    let rows = w.audit("agent:general").await;
    assert!(rows.iter().any(|r| r.0 == "deny" && r.1 == "nested_budget_exceeded" && r.2.as_deref() == Some(VIA)), "{rows:?}");
    // A dead turn: audited by admission.
    let mut claims = w.claims(VIA);
    claims.turn_id = Some("ended".into());
    let (status, v) = w.post(&w.token(&claims), &go()).await;
    assert_eq!((status, code(&v).as_str()), (401, "turn_ended"), "{v}");
    let rows = w.audit("agent-runs").await;
    assert!(rows.iter().any(|r| r.0 == "deny" && r.1 == "turn_ended"), "{rows:?}");
    // The depth limit: a child token of the run could not call anything, so it cannot start one.
    let mut deep = w.claims(VIA);
    deep.depth = 3;
    let (status, v) = w.post(&w.token(&deep), &go()).await;
    assert_eq!((status, code(&v).as_str()), (403, "depth_exceeded"), "{v}");
    // An undeclared capability name is refused as unknown.
    let (status, v) = w.post(&w.token(&w.claims("capability:ghost")), &go()).await;
    assert_eq!((status, code(&v).as_str()), (403, "via_unknown"), "{v}");
}

#[tokio::test]
async fn unauthenticated_requests_are_refused_before_anything() {
    let w = world(Opts::default()).await;
    let (status, v) = w.post("garbage", &go()).await;
    assert_eq!((status, code(&v).as_str()), (401, "invalid_token"), "{v}");
    let resp = reqwest::Client::new().post(format!("http://{}/v1/agent-runs", w.addr)).body("{}").send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    // GET is the capability run list (capability-started background runs): authenticated like the others.
    let resp = reqwest::Client::new().get(format!("http://{}/v1/agent-runs", w.addr)).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    let resp = reqwest::Client::new().delete(format!("http://{}/v1/agent-runs", w.addr)).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 405, "only POST and GET");
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit").fetch_one(&w.pool).await.unwrap();
    assert_eq!(n, 0, "no verified principal, no audit row");
}

/// A launcher that holds every request until released.
struct Hold {
    entered: AtomicUsize,
    release: tokio::sync::Notify,
    open: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl AgentLauncher for Hold {
    async fn start(&self, _request: AgentRunRequest) -> AgentRunOutcome {
        self.entered.fetch_add(1, Ordering::SeqCst);
        while !self.open.load(Ordering::SeqCst) {
            let _ = tokio::time::timeout(Duration::from_millis(20), self.release.notified()).await;
        }
        AgentRunOutcome::Ok(AgentRunResult { run_id: Uuid::new_v4(), status: kubeclaw_store::agent_run::RunStatus::Completed, is_error: false, content: vec![json!({"type": "text", "text": "held"})], anchor: kubeclaw_store::run_export::Anchor::Run(Uuid::nil()) })
    }
}

#[tokio::test]
async fn permit_pool_and_sub_cap() {
    let hold = Arc::new(Hold { entered: AtomicUsize::new(0), release: tokio::sync::Notify::new(), open: false.into() });
    // The general pool has ONE permit: a handler that took it could not hold more than one request.
    let w = Arc::new(world(Opts { launcher: Some(hold.clone()), max_in_flight: Some(1), ..Opts::default() }).await);
    for name in ["other", "third"] {
        seed_capability_with_uses(&w.pool, name, "http://x.test/mcp", json!({"agents": ["general"]})).await;
    }
    let token = |cap: &str| w.token(&w.claims(&format!("capability:{cap}")));
    let spawn = |cap: &'static str| {
        let (w, t) = (w.clone(), token(cap));
        tokio::spawn(async move { w.post(&t, &go()).await })
    };
    let wait_entered = |n: usize| {
        let hold = hold.clone();
        async move {
            for _ in 0..500 {
                if hold.entered.load(Ordering::SeqCst) == n {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("never reached {n} held requests, at {}", hold.entered.load(Ordering::SeqCst));
        }
    };
    let mut held = vec![];
    for _ in 0..4 {
        held.push(spawn("echo"));
    }
    wait_entered(4).await;
    // The 5th from the same capability: 429; another capability still gets through.
    let (status, v) = tokio::time::timeout(Duration::from_secs(5), w.post(&token("echo"), &go())).await.expect("the 5th request of one capability must be refused, not held");
    assert_eq!((status, code(&v).as_str()), (429, "concurrency_cap"), "{v}");
    let concurrency_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE reason = 'concurrency_cap'").fetch_one(&w.pool).await.unwrap();
    assert_eq!(concurrency_rows, 0, "a concurrency 429 is not audited, as everywhere in the gateway");
    held.push(spawn("other"));
    wait_entered(5).await;
    for _ in 0..3 {
        held.push(spawn("other"));
    }
    wait_entered(8).await;
    // 8 in flight: the 9th overall, from a capability with room, is refused by the pool.
    let (status, v) = tokio::time::timeout(Duration::from_secs(5), w.post(&token("third"), &go())).await.expect("the 9th request must be refused, not held");
    assert_eq!((status, code(&v).as_str()), (429, "concurrency_cap"), "{v}");
    assert_eq!(hold.entered.load(Ordering::SeqCst), 8, "the refused requests never reached the launcher");
    // Releasing frees both counters.
    hold.open.store(true, Ordering::SeqCst);
    hold.release.notify_waiters();
    for h in held {
        let (status, v) = h.await.unwrap();
        assert_eq!(status, 200, "{v}");
    }
    let (status, v) = w.post(&token("echo"), &go()).await;
    assert_eq!(status, 200, "the permits were released: {v}");
}

/// C4: `/v1/agent-runs` keeps its own pool. With the pre-auth pool and every route pool at ONE permit, and that one pre-auth permit
/// held by a stalled request on another route, four run requests of one capability are still admitted (their own pool of 8 and 4 per
/// capability), while the other route is refused.
#[tokio::test]
async fn agent_runs_keep_their_own_pool() {
    let hold = Arc::new(Hold { entered: AtomicUsize::new(0), release: tokio::sync::Notify::new(), open: false.into() });
    let w = Arc::new(world(Opts { launcher: Some(hold.clone()), max_in_flight: Some(1), ..Opts::default() }).await);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(1);
    let stalled = tokio::spawn({
        let url = format!("http://{}/v1/messages", w.addr);
        async move { reqwest::Client::new().post(url).body(reqwest::Body::wrap_stream(tokio_stream::wrappers::ReceiverStream::new(rx))).send().await }
    });
    tx.send(Ok(bytes::Bytes::from_static(b"{"))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let refused = reqwest::Client::new().post(format!("http://{}/v1/messages", w.addr)).body("{}").send().await.unwrap();
    assert_eq!(refused.status().as_u16(), 429, "positive control: the shared pre-auth pool is full");
    let token = w.token(&w.claims(VIA));
    let mut held = vec![];
    for _ in 0..4 {
        let (w, t) = (w.clone(), token.clone());
        held.push(tokio::spawn(async move { w.post(&t, &go()).await }));
    }
    for _ in 0..500 {
        if hold.entered.load(Ordering::SeqCst) == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(hold.entered.load(Ordering::SeqCst), 4, "all four run requests reached the launcher despite the full gateway pools");
    hold.open.store(true, Ordering::SeqCst);
    hold.release.notify_waiters();
    for h in held {
        assert_eq!(h.await.unwrap().0, 200);
    }
    drop(tx);
    let _ = stalled.await;
}

/// A launcher that answers a scripted outcome and records what it was given.
struct Script {
    outcome: std::sync::Mutex<AgentRunOutcome>,
    seen: std::sync::Mutex<Vec<AgentRunRequest>>,
}

impl Script {
    fn new(outcome: AgentRunOutcome) -> Arc<Self> {
        Arc::new(Script { outcome: std::sync::Mutex::new(outcome), seen: Default::default() })
    }
}

#[async_trait::async_trait]
impl AgentLauncher for Script {
    async fn start(&self, request: AgentRunRequest) -> AgentRunOutcome {
        self.seen.lock().unwrap().push(request);
        self.outcome.lock().unwrap().clone()
    }
}

fn ok_result() -> AgentRunOutcome {
    AgentRunOutcome::Ok(AgentRunResult { run_id: Uuid::new_v4(), status: kubeclaw_store::agent_run::RunStatus::Completed, is_error: false, content: vec![json!({"type": "text", "text": "x"})], anchor: kubeclaw_store::run_export::Anchor::Run(Uuid::nil()) })
}

#[tokio::test]
async fn the_budget_unit_is_refunded_exactly_for_admission_refusals() {
    let script = Script::new(ok_result());
    let w = world(Opts { launcher: Some(script.clone()), ..Opts::default() }).await;
    let token = w.token(&w.claims(VIA));
    // (outcome, status, units kept after it, the deny row it leaves on `agent:general`)
    let cases: Vec<(&str, AgentRunOutcome, u16, u32, Option<&str>)> = vec![
        ("ok", ok_result(), 200, 1, None),
        ("turn ended", AgentRunOutcome::TurnEnded, 401, 1, Some("turn_ended")),
        ("internal", AgentRunOutcome::Internal, 500, 1, None),
        ("refused", AgentRunOutcome::Refused("quota".into()), 403, 1, Some("not_permitted")),
        ("denied", AgentRunOutcome::Denied("nope".into()), 403, 1, None),
        ("bad request", AgentRunOutcome::BadRequest, 400, 1, Some("invalid_request_error")),
        // D9: the same key as "refused" inside the window, so its row is suppressed.
        ("expired", AgentRunOutcome::Expired, 403, 1, None),
        ("unavailable", AgentRunOutcome::Unavailable, 503, 1, Some("operation_not_configured")),
    ];
    let mut kept = 0u32;
    let mut rows: Vec<String> = vec![];
    for (name, outcome, status, keeps, row) in cases {
        *script.outcome.lock().unwrap() = outcome;
        let (got, v) = w.post(&token, &go()).await;
        assert_eq!(got, status, "{name}: {v}");
        if name == "refused" {
            assert_eq!(message(&v), "quota", "{name}: {v}");
        }
        if name == "expired" {
            assert_eq!(message(&v), EXPIRES_SOON, "{name}: {v}");
        }
        // Units kept: the ones that must stay spent (ok, turn ended, internal) accumulate; the refunded ones do not.
        kept += u32::from(matches!(name, "ok" | "turn ended" | "internal"));
        let _ = keeps;
        w.assert_budget(kept);
        rows.extend(row.map(str::to_string));
        let got_rows: Vec<String> = w.audit("agent:general").await.into_iter().map(|r| r.1).collect();
        assert_eq!(got_rows, rows, "{name}: audit rows");
    }
    assert_eq!(script.seen.lock().unwrap().len(), 8, "every request reached the launcher");
}

#[tokio::test]
async fn the_launcher_gets_the_exp_of_the_verified_token() {
    let script = Script::new(ok_result());
    let w = world(Opts { launcher: Some(script.clone()), ..Opts::default() }).await;
    let token = w.ring.mint_delegation(&w.claims(VIA), Duration::from_secs(3600)).unwrap();
    let (_, exp) = w.ring.verify_delegation_with_exp(&token).unwrap();
    assert_eq!(w.post(&token, &go()).await.0, 200);
    let other = w.ring.mint_delegation(&w.claims(VIA), Duration::from_secs(1800)).unwrap();
    let (_, other_exp) = w.ring.verify_delegation_with_exp(&other).unwrap();
    assert_eq!(w.post(&other, &go()).await.0, 200);
    let seen: Vec<i64> = script.seen.lock().unwrap().iter().map(|r| r.token_exp).collect();
    assert_eq!(seen, vec![exp, other_exp], "each request carries its own token's exp");
    assert_ne!(exp, other_exp);
}

#[tokio::test]
async fn an_unwired_launcher_is_503_and_spends_nothing() {
    let w = world(Opts { unwired: true, ..Opts::default() }).await;
    let (status, v) = w.go().await;
    assert_eq!((status, code(&v).as_str()), (503, "agent_runs_unavailable"), "{v}");
    w.assert_budget(0);
    assert_eq!(w.audit("agent:general").await, vec![("deny".to_string(), "operation_not_configured".to_string(), Some(VIA.to_string()))]);
    assert_eq!(w.runs().await, 0);
}

#[tokio::test]
async fn every_response_is_no_store() {
    let w = world(Opts { llm: vec![text_turn("OK")], ..Opts::default() }).await;
    let post = |token: String, body: String| {
        let url = format!("http://{}/v1/agent-runs", w.addr);
        async move {
            let r = reqwest::Client::new().post(url).header("x-kubeclaw-delegation", token).body(body).send().await.unwrap();
            (r.status().as_u16(), r.headers().get("cache-control").map(|v| v.to_str().unwrap().to_string()))
        }
    };
    let mut nested = w.claims(VIA);
    nested.agent_run = Some(Uuid::new_v4().to_string());
    for (what, status, token, body) in [
        ("bad token", 401, "garbage".to_string(), go().to_string()),
        ("bad body", 400, w.token(&w.claims(VIA)), "nope".to_string()),
        ("nested", 403, w.token(&nested), go().to_string()),
        ("ok", 200, w.token(&w.claims(VIA)), go().to_string()),
    ] {
        let (got, cache) = post(token, body).await;
        assert_eq!(got, status, "{what}");
        assert_eq!(cache.as_deref(), Some("no-store"), "{what}");
    }
}

#[tokio::test]
async fn body_refusals_are_audited_and_spend_nothing() {
    let w = world(Opts { body_read_timeout: Some(Duration::from_millis(300)), ..Opts::default() }).await;
    let token = w.token(&w.claims(VIA));
    let mut expected: Vec<&str> = vec![];
    for (label, status, reason, body) in [
        ("duplicate key", 400, "invalid_request_error", r#"{"profile":"general","task":"go","task":"again"}"#.to_string()),
        ("unknown key", 400, "invalid_request_error", json!({"profile": "general", "task": "go", "extra": 1}).to_string()),
        ("not json", 400, "invalid_request_error", "nope".to_string()),
        ("too large", 413, "request_too_large", json!({"profile": "general", "task": "x".repeat(70_000)}).to_string()),
    ] {
        let (s, v) = w.post_raw(&token, body).await;
        assert_eq!(s, status, "{label}: {v}");
        // D9: the three 400s share one key, so only the first writes a row.
        if !expected.contains(&reason) {
            expected.push(reason);
        }
        let got: Vec<String> = w.audit("agent-runs").await.into_iter().map(|r| r.1).collect();
        assert_eq!(got, expected, "{label}");
        assert!(w.audit("agent-runs").await.iter().all(|r| r.0 == "deny" && r.2.as_deref() == Some(VIA)));
    }
    // A client that stalls mid-body: 408, audited.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut tcp = tokio::net::TcpStream::connect(w.addr).await.unwrap();
    let head = format!(
        "POST /v1/agent-runs HTTP/1.1\r\nHost: x\r\nx-kubeclaw-delegation: {token}\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{{"
    );
    tcp.write_all(head.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(10), tcp.read(&mut buf)).await.expect("the stalled body must be refused").unwrap();
    let text = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(text.starts_with("HTTP/1.1 408"), "{text}");
    expected.push("request_timeout");
    let got: Vec<String> = w.audit("agent-runs").await.into_iter().map(|r| r.1).collect();
    assert_eq!(got, expected, "the read timeout is audited");
    w.assert_nothing_spent(w.runs().await);
}

#[tokio::test]
async fn an_audit_write_failure_is_a_500() {
    let w = world(Opts::default()).await;
    let mut nested = w.claims(VIA);
    nested.agent_run = Some(Uuid::new_v4().to_string());
    // Twin: the audit table works, and a refusal is an ordinary audited 4xx (a body refusal, so the nested refusal below is the first on its own key, D9).
    let (status, v) = w.post_raw(&w.token(&w.claims(VIA)), "nope".to_string()).await;
    assert_eq!((status, code(&v).as_str()), (400, "invalid_request_error"), "{v}");
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'audit is down'; END $$; \
         CREATE TRIGGER refuse_audit BEFORE INSERT ON authz_audit FOR EACH ROW EXECUTE FUNCTION refuse_audit();",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    // The same refusal can no longer be recorded: it fails closed as 500, not as the 403 it would have been.
    let (status, v) = w.post(&w.token(&nested), &go()).await;
    assert_eq!((status, code(&v).as_str()), (500, "internal_error"), "{v}");
    // So does a body refusal that is the first on its key (an oversize body: the twin's key is already spent).
    let big = json!({"profile": "general", "task": "x".repeat(70_000)}).to_string();
    let (status, v) = w.post_raw(&w.token(&w.claims(VIA)), big).await;
    assert_eq!((status, code(&v).as_str()), (500, "internal_error"), "{v}");
    w.assert_nothing_spent(w.runs().await);
}

#[tokio::test]
async fn a_client_that_disconnects_cancels_the_run_and_frees_its_permits() {
    // One permit in total and one per capability: a leaked permit would refuse the next request.
    let w = world(Opts {
        hold_tool: true,
        permits: Some((1, 1)),
        llm: vec![common::tool_call("r1", "http_get", json!({})), text_turn("AFTER")],
        ..Opts::default()
    })
    .await;
    let jobs = w.jobs.clone().expect("the held tool's Job runner");
    let token = w.token(&w.claims(VIA));
    let url = format!("http://{}/v1/agent-runs", w.addr);
    let request = tokio::spawn(async move {
        reqwest::Client::new().post(url).header("x-kubeclaw-delegation", token).body(go().to_string()).send().await
    });
    tokio::time::timeout(Duration::from_secs(30), jobs.wait_for_received("http_get", 1)).await.expect("the run never reached its inner tool");
    let (running,): (i64,) = sqlx::query_as("SELECT count(*) FROM agent_run WHERE status = 'running'").fetch_one(&w.pool).await.unwrap();
    assert_eq!(running, 1, "the run is in flight");
    // The client goes away: its request future is dropped and the connection closes.
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    let mut statuses: Vec<String> = vec![];
    for _ in 0..200 {
        statuses = sqlx::query_scalar("SELECT status FROM agent_run").fetch_all(&w.pool).await.unwrap();
        if statuses == ["cancelled"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(statuses, ["cancelled"], "the dropped request's run is cancelled, not left running");
    // The permits came back: a later request is accepted and runs (its model answers at once).
    let (status, v) = w.go().await;
    assert_eq!(status, 200, "the permits were released: {v}");
}

#[tokio::test]
async fn a_gateway_started_foreground_run_takes_its_root_from_the_claim_tree() {
    let script = Script::new(ok_result());
    let w = world(Opts { launcher: Some(script.clone()), ..Opts::default() }).await;
    let root = Uuid::new_v4();
    let mut with_tree = w.claims(VIA);
    with_tree.tree = Some(root.to_string());
    assert_eq!(w.post(&w.token(&with_tree), &go()).await.0, 200);
    assert_eq!(w.post(&w.token(&w.claims(VIA)), &go()).await.0, 200);
    let seen = script.seen.lock().unwrap();
    assert_eq!(seen.iter().map(|r| r.tree).collect::<Vec<_>>(), vec![Some(root), None], "the root is the verified claim's tree, and none without one");
}
