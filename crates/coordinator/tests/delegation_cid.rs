//! A turn-mode delegation is accepted by the gateway only while the call it was minted for is in flight
//! (docs/specs/2026-12-25-v2-token-binding.md). Every test runs a REAL turn: the delegation under test is the one the turn's own mint site handed to the capability, a tool
//! Job or a guard hook, captured from the fake, and presented to a real gateway router over the turn's own `LiveTurns`.

mod common;

use common::forward_world::{messages_body, new_turn_id, post_json, World};

use common::{
    done, grant_both, insert_channel, insert_user, seed_capability, seed_capability_with_uses, tool,
};
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use kubeclaw_coordinator::capability::within;
use kubeclaw_coordinator::fake_sync::Gate;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::jobs::fake::FakeJobRunner;
use kubeclaw_coordinator::jobs::JobResult;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::output_rules::OutputRules;
use kubeclaw_coordinator::turn::{TurnDeps, TurnKind};
use kubeclaw_coordinator::{run_turn, CallResult, CapabilityClient, FakeCapability, McpTool};
use kubeclaw_policy::SqlPolicyEngine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const CHAN: &str = "chan-cid";
const CONV: &str = "conv-cid";
const HANG: Duration = Duration::from_secs(20);
const CALL: &str = "kubeclaw.on_tool_call";
const GUARD_EP: &str = "http://g.test/mcp";
/// The refusal counter is process-wide: the tests that read its delta take turns.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const REFUSED: &str = "kubeclaw_gateway_delegation_refused_total{reason=\"call_ended\"}";

/// A client that cuts the one tool `slow` off after `limit`, as the HTTP client's request timeout does (the call is dropped).
struct Deadline {
    inner: Arc<FakeCapability>,
    limit: Duration,
}

#[async_trait::async_trait]
impl CapabilityClient for Deadline {
    async fn list_tools(&self, endpoint: &str, token: &str) -> anyhow::Result<Vec<McpTool>> {
        self.inner.list_tools(endpoint, token).await
    }
    async fn call_tool(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: Value,
        delegation: Option<&str>,
        call: &kubeclaw_coordinator::capability::CallContext,
    ) -> anyhow::Result<CallResult> {
        self.inner
            .call_tool(endpoint, token, tool, arguments, delegation, call)
            .await
    }
    async fn call_tool_with_meta(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: Value,
        delegation: Option<&str>,
        user_credentials: Option<&kubeclaw_coordinator::capability::UserCredentialToken>,
        call: &kubeclaw_coordinator::capability::CallContext,
    ) -> anyhow::Result<kubeclaw_coordinator::capability::CallOutcome> {
        let fut = self.inner.call_tool_with_meta(
            endpoint,
            token,
            tool,
            arguments,
            delegation,
            user_credentials,
            call,
        );
        if tool == "slow" {
            within(self.limit, fut).await
        } else {
            fut.await
        }
    }
}

struct W {
    pool: sqlx::PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    gw: std::net::SocketAddr,
    cap: Arc<FakeCapability>,
    jobs: Arc<FakeJobRunner>,
    alice: kubeclaw_store::PrincipalId,
    /// Opened to let `outer__run` return, `outer__hold` return, the guard hook return and the tool Job return.
    run: Arc<Gate>,
    hold: Arc<Gate>,
    hook: Arc<Gate>,
    job: Arc<Gate>,
}

#[derive(Default)]
struct Opts {
    guard: bool,
    job_tool: bool,
}

fn text(t: &str) -> CallResult {
    CallResult {
        content: json!([{"type": "text", "text": t}]),
        is_error: false,
        structured_content: None,
    }
}

fn calls(names: &[&str]) -> Vec<Vec<StreamEvent>> {
    let mut script: Vec<Vec<StreamEvent>> = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            vec![
                StreamEvent::ToolCall {
                    id: format!("c{i}"),
                    name: (*n).to_string(),
                    arguments: json!({}),
                },
                StreamEvent::End {
                    stop_reason: "tool_use".into(),
                },
            ]
        })
        .collect();
    script.push(done());
    script
}

/// alice on `CHAN`; capability `outer` (uses `mail`) with the tools `run`, `hold` and `slow`; `mail` (uses `rag`) with `plain`; `rag`.
async fn world(script: Vec<Vec<StreamEvent>>, opts: Opts) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    seed_capability_with_uses(
        &pool,
        "outer",
        "http://outer.test/mcp",
        json!({"capabilities": ["mail"]}),
    )
    .await;
    seed_capability_with_uses(
        &pool,
        "mail",
        "http://mail.test/mcp",
        json!({"capabilities": ["rag"]}),
    )
    .await;
    seed_capability(&pool, "rag", "http://rag.test/mcp", &[]).await;
    for c in ["outer", "mail", "rag"] {
        grant_both(&pool, &alice, CHAN, &format!("capability:{c}")).await;
    }
    if opts.guard {
        sqlx::query(
            "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses, hook_config) \
             VALUES ('g', $1, $2, '{}', ARRAY['kubeclaw.on_tool_call'], '{\"capabilities\": [\"mail\"]}'::jsonb, $3)",
        )
        .bind(format!("registry.example/g@sha256:{}", "0".repeat(64)))
        .bind(GUARD_EP)
        .bind(json!({ CALL: {} }))
        .execute(&pool)
        .await
        .unwrap();
        grant_both(&pool, &alice, CHAN, "capability:g").await;
    }
    let (run, hold, hook, job) = (
        Arc::new(Gate::new()),
        Arc::new(Gate::new()),
        Arc::new(Gate::new()),
        Arc::new(Gate::new()),
    );
    let never = Arc::new(Gate::new());
    let mut fake = FakeCapability::new(
        vec![tool("run"), tool("hold"), tool("slow"), tool("plain")],
        HashMap::from([
            ("run".to_string(), text("ran")),
            ("hold".to_string(), text("held")),
            ("plain".to_string(), text("plain-ok")),
        ]),
    )
    .with_wait_for("run", run.clone())
    .with_wait_for("hold", hold.clone())
    .with_wait_for("slow", never);
    if opts.guard {
        fake = fake
            .with_endpoint_answer(
                GUARD_EP,
                CALL,
                CallResult {
                    content: json!([]),
                    is_error: false,
                    structured_content: None,
                },
                None,
            )
            .with_wait_for(CALL, hook.clone());
    }
    let cap = Arc::new(fake);
    let llm = Arc::new(FakeLlm::scripted(script));
    let client: Arc<dyn CapabilityClient> = Arc::new(Deadline {
        inner: cap.clone(),
        limit: Duration::from_secs(6),
    });
    let mut d = common::rich_deps(
        pool.clone(),
        llm,
        client,
        Arc::new(common::RecordingSink::default()),
    );
    let jobs = Arc::new({
        let mut j = FakeJobRunner::new(HashMap::from([(
            "jobtool".to_string(),
            JobResult::Ok(json!({"content": [], "isError": false})),
        )]));
        j = j.with_wait_for("jobtool", job.clone());
        j
    });
    if opts.job_tool {
        sqlx::query("INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, uses) VALUES ('jobtool', $1, 'd', '{}'::jsonb, '{}', '{}'::jsonb, 40, false, '{\"capabilities\": [\"mail\"]}'::jsonb)")
            .bind(format!("registry.example/jobtool@sha256:{}", "0".repeat(64)))
            .execute(&pool)
            .await
            .unwrap();
        common::grant_role(
            &pool,
            "user",
            &alice.0.to_string(),
            "invoke",
            "tool:jobtool",
        )
        .await;
        common::grant_role(&pool, "channel_instance", CHAN, "invoke", "tool:jobtool").await;
    }
    d.jobs = jobs.clone();
    let deps = Arc::new(d);
    let ring = deps.keyring.clone().expect("rich deps carry a key ring");
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring),
        deps.live_turns.clone(),
        GatewayConfig::from_lookup(|_| None).unwrap(),
        "http://127.0.0.1:1",
    )
    .unwrap()
    .with_capabilities(cap.clone());
    state.set_output_rules(OutputRules::empty());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw = listener.local_addr().unwrap();
    let app = router(Arc::new(state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    W {
        pool,
        _g: g,
        deps,
        gw,
        cap,
        jobs,
        alice,
        run,
        hold,
        hook,
        job,
    }
}

type Turn = tokio::task::JoinHandle<anyhow::Result<()>>;

fn start_turn(w: &W) -> Turn {
    let deps = w.deps.clone();
    let pool = w.pool.clone();
    let alice = w.alice;
    tokio::spawn(async move {
        let mut ctx = common::turn_ctx(&pool, alice, CHAN, CONV).await;
        ctx.kind = TurnKind::Inbound;
        run_turn(&deps, ctx, Some("go".into()), Vec::new())
            .await
            .map(|_| ())
    })
}

async fn finish(t: Turn) {
    tokio::time::timeout(HANG, t)
        .await
        .expect("the turn hung")
        .unwrap()
        .expect("run_turn");
}

/// The delegation the capability received with its call of `tool`, once that call is in flight.
async fn delegation_of(w: &W, tool: &str) -> String {
    tokio::time::timeout(HANG, async {
        loop {
            let found = w
                .cap
                .calls_with_delegation()
                .into_iter()
                .find(|((_, _, t), d)| t == tool && d.is_some())
                .and_then(|(_, d)| d);
            if let Some(d) = found {
                return d;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no call of {tool} carried a delegation"))
}

/// A `mail__plain` call through the gateway under `token`: (status, JSON body).
async fn gateway_call(gw: std::net::SocketAddr, token: &str, name: &str) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{gw}/mcp"))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": {}}}))
        .send()
        .await
        .unwrap();
    (
        resp.status().as_u16(),
        resp.json::<Value>().await.unwrap_or(Value::Null),
    )
}

fn code(v: &Value) -> String {
    v["error"]["message"]
        .as_str()
        .and_then(|m| m.split(':').next())
        .unwrap_or("")
        .to_string()
}

fn metric(series: &str) -> f64 {
    kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| {
            l.strip_prefix(series)
                .and_then(|r| r.trim().parse::<f64>().ok())
        })
        .unwrap_or(0.0)
}

async fn accepted(w: &W, token: &str, name: &str, why: &str) {
    let (s, v) = gateway_call(w.gw, token, name).await;
    assert_eq!(
        (s, v["result"]["isError"].clone()),
        (200, json!(false)),
        "{why}: {v}"
    );
}

async fn call_ended(w: &W, token: &str, name: &str, why: &str) {
    let (s, v) = gateway_call(w.gw, token, name).await;
    assert_eq!((s, code(&v).as_str()), (401, "call_ended"), "{why}: {v}");
    assert_eq!(v["error"]["type"], "authentication_error", "{v}");
    assert_eq!(
        v["error"]["message"], "call_ended: the call this token was issued for has ended",
        "{v}"
    );
}

/// Mutation checks: removing the membership test in `require_call_in_flight` fails this, the two timeout and Job tests and the guard test.
#[tokio::test]
async fn a_capability_calls_delegation_is_refused_call_ended_after_the_call_returns_and_accepted_while_it_runs(
) {
    let _s = SERIAL.lock().await;
    let w = world(calls(&["outer__run", "outer__hold"]), Opts::default()).await;
    let before = metric(REFUSED);
    let turn = start_turn(&w);
    let first = delegation_of(&w, "run").await;
    accepted(
        &w,
        &first,
        "mail__plain",
        "positive control: the call is in flight",
    )
    .await;
    // A transport retry inside the one dispatch presents the same delegation again: still in flight.
    accepted(
        &w,
        &first,
        "mail__plain",
        "a retry with the same delegation",
    )
    .await;
    w.run.open();
    let second = delegation_of(&w, "hold").await;
    assert_ne!(first, second, "each call has its own delegation");
    // The turn is still live (it is inside its second call): the refusal is the call's, not the turn's.
    call_ended(&w, &first, "mail__plain", "the call returned").await;
    accepted(&w, &second, "mail__plain", "the turn's current call").await;
    assert_eq!(metric(REFUSED) - before, 1.0, "the refusal is counted once");
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny' AND reason LIKE 'call_ended%'")
        .bind(w.alice.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(audited, 1, "the refusal is audited like turn_ended");
    w.hold.open();
    finish(turn).await;
}

/// The refusal is final across a retry: the same dead token is refused again, each time counted.
#[tokio::test]
async fn the_refusal_is_audited_and_counted() {
    let _s = SERIAL.lock().await;
    let w = world(calls(&["outer__run", "outer__hold"]), Opts::default()).await;
    let turn = start_turn(&w);
    let first = delegation_of(&w, "run").await;
    w.run.open();
    let _second = delegation_of(&w, "hold").await;
    let before = metric(REFUSED);
    for _ in 0..2 {
        call_ended(&w, &first, "mail__plain", "dead").await;
    }
    assert_eq!(metric(REFUSED) - before, 2.0);
    // The audit row is rate-limited per (code, via, principal, resource): the repeat writes none, the counter still counts it.
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny' AND reason LIKE 'call_ended%' AND via = 'capability:outer'")
        .bind(w.alice.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    assert!(kubeclaw_coordinator::metrics::render_all()
        .contains("kubeclaw_gateway_delegation_refused_total{reason=\"call_ended\"}"));
    w.hold.open();
    finish(turn).await;
}

#[tokio::test]
async fn a_timed_out_capability_calls_delegation_is_refused_while_the_turn_goes_on() {
    let _s = SERIAL.lock().await;
    let w = world(calls(&["outer__slow", "outer__hold"]), Opts::default()).await;
    let turn = start_turn(&w);
    let slow = delegation_of(&w, "slow").await;
    accepted(&w, &slow, "mail__plain", "in flight before the timeout").await;
    // The client drops the call at its limit: the dispatch returns and the model's next call starts.
    let hold = delegation_of(&w, "hold").await;
    call_ended(&w, &slow, "mail__plain", "the call timed out").await;
    accepted(&w, &hold, "mail__plain", "the next call").await;
    w.hold.open();
    finish(turn).await;
}

#[tokio::test]
async fn a_nested_child_dies_with_its_parent() {
    let _s = SERIAL.lock().await;
    let w = world(calls(&["outer__run", "outer__hold"]), Opts::default()).await;
    let turn = start_turn(&w);
    let parent = delegation_of(&w, "run").await;
    // `outer` calls `mail`, whose own `uses` make the gateway mint it a child delegation for the callee call.
    accepted(&w, &parent, "mail__plain", "the parent's call").await;
    let child = delegation_of(&w, "plain").await;
    assert_ne!(child, parent);
    let ring = w.deps.keyring.as_ref().unwrap();
    let (p, c) = (
        ring.verify_delegation(&parent).unwrap(),
        ring.verify_delegation(&child).unwrap(),
    );
    assert_eq!(
        (c.via.as_str(), c.depth),
        ("capability:mail", 2),
        "the callee's token"
    );
    assert_eq!(c.cid, p.cid, "the child carries its parent's call id");
    accepted(&w, &child, "rag__plain", "the child while the parent runs").await;
    w.run.open();
    let _hold = delegation_of(&w, "hold").await;
    call_ended(
        &w,
        &child,
        "rag__plain",
        "the parent returned: its descendants go with it",
    )
    .await;
    call_ended(&w, &parent, "mail__plain", "and so does the parent").await;
    w.hold.open();
    finish(turn).await;
}

#[tokio::test]
async fn a_foreground_tool_jobs_delegation_dies_when_the_job_returns() {
    let _s = SERIAL.lock().await;
    let w = world(
        calls(&["jobtool", "outer__hold"]),
        Opts {
            job_tool: true,
            ..Opts::default()
        },
    )
    .await;
    let turn = start_turn(&w);
    let token = tokio::time::timeout(HANG, async {
        loop {
            if let Some(Some(d)) = w.jobs.delegations_for("jobtool").first().cloned() {
                return d;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the Job was handed a delegation");
    accepted(&w, &token, "mail__plain", "the Job is running").await;
    w.job.open();
    let _hold = delegation_of(&w, "hold").await;
    call_ended(&w, &token, "mail__plain", "the Job returned").await;
    w.hold.open();
    finish(turn).await;
}

#[tokio::test]
async fn a_guard_hook_delegation_dies_when_the_hook_returns() {
    let _s = SERIAL.lock().await;
    let w = world(
        calls(&["outer__hold"]),
        Opts {
            guard: true,
            ..Opts::default()
        },
    )
    .await;
    let turn = start_turn(&w);
    let hook = delegation_of(&w, CALL).await;
    let ring = w.deps.keyring.as_ref().unwrap();
    assert_eq!(
        ring.verify_delegation(&hook).unwrap().via,
        "capability:g",
        "the hook's own delegation"
    );
    accepted(&w, &hook, "mail__plain", "the hook is running").await;
    w.hook.open();
    // The guard phase returned and the judged call is in flight: the turn is live, the hook's call is over.
    let hold = delegation_of(&w, "hold").await;
    call_ended(&w, &hook, "mail__plain", "the hook returned").await;
    accepted(&w, &hold, "mail__plain", "the judged call").await;
    w.hold.open();
    finish(turn).await;
}

#[tokio::test]
async fn a_token_for_a_turn_that_is_not_live_is_turn_ended_not_call_ended() {
    let _s = SERIAL.lock().await;
    let w = world(calls(&["outer__run", "outer__hold"]), Opts::default()).await;
    let turn = start_turn(&w);
    let token = delegation_of(&w, "run").await;
    let ring = w.deps.keyring.as_ref().unwrap();
    // The same call id under another turn id is not in that turn's set (here: not a live turn at all).
    let mut claims: DelegationClaims = ring.verify_delegation(&token).unwrap();
    claims.turn_id = Some("another-turn".into());
    let foreign = ring
        .mint_delegation(&claims, Duration::from_secs(60))
        .unwrap();
    let (s, v) = gateway_call(w.gw, &foreign, "mail__plain").await;
    assert_eq!((s, code(&v).as_str()), (401, "turn_ended"), "{v}");
    assert_eq!(claims.mode, DelegationMode::Turn);
    w.run.open();
    let _hold = delegation_of(&w, "hold").await;
    w.hold.open();
    finish(turn).await;
    // The turn ended: its set went with it, and a token of the finished call is refused as the turn's.
    let (s, v) = gateway_call(w.gw, &token, "mail__plain").await;
    assert_eq!((s, code(&v).as_str()), (401, "turn_ended"), "{v}");
}

/// A turn-mode delegation with no call id is never signed, so admission never has to read an absent one (verification refuses a
/// signed one too: `delegation_cid_shape_table` in the broker).
#[test]
fn a_turn_delegation_without_a_cid_cannot_be_minted() {
    let ring = kubeclaw_broker::KeyRing::generate("k1");
    let claims = DelegationClaims {
        tree: None,
        cid: None,
        agent_run: None,
        guard_hops: None,
        sub: uuid::Uuid::new_v4().to_string(),
        via: "capability:outer".into(),
        mode: DelegationMode::Turn,
        turn_id: Some("t".into()),
        channel_instance: Some(CHAN.into()),
        conversation_ref: Some(CONV.into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    assert!(ring
        .mint_delegation(&claims, Duration::from_secs(60))
        .is_err());
}

/// One request to a replica's `/v1/messages`.
async fn messages(addr: std::net::SocketAddr, token: &str) -> common::forward_world::Reply {
    post_json(addr, "/v1/messages", token, &[], &messages_body()).await
}

#[tokio::test]
async fn the_owner_admits_and_the_other_replica_forwards() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.replica().await, w.replica().await);
    let turn = new_turn_id();
    let _live = w.own_turn(&a, &turn).await;
    let call = a.live.open_call(&turn).expect("the owner's turn is live");
    let token = w.mint_turn_token_for_call(&turn, None, &call.cid().to_string());
    // The call is in flight on the owner: both the owner and the replica that forwards to it admit it.
    assert_eq!(messages(a.addr, &token).await.status, 200);
    let r = messages(b.addr, &token).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(w.upstream.calls(), 2, "both reached the upstream");
    // The call returns on the owner: the set the forwarded request is judged against no longer holds it.
    drop(call);
    for addr in [a.addr, b.addr] {
        let r = messages(addr, &token).await;
        assert_eq!(
            (r.status, r.code().as_str()),
            (401, "call_ended"),
            "{}",
            r.text
        );
    }
    assert_eq!(w.upstream.calls(), 2, "a refused call reaches no upstream");
}

#[tokio::test]
async fn a_moved_owner_refuses_the_old_cid_and_the_resumed_turns_new_call_works() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.replica().await, w.replica().await);
    let turn = new_turn_id();
    let on_a = w.own_turn(&a, &turn).await;
    let old_call = a.live.open_call(&turn).unwrap();
    let old = w.mint_turn_token_for_call(&turn, None, &old_call.cid().to_string());
    assert_eq!(
        messages(b.addr, &old).await.status,
        200,
        "positive control: the first call is admitted through the forwarder"
    );
    // The owner is lost: the turn row moves, the old replica's registration and set are gone with it.
    w.move_turn(&turn, b.id).await;
    drop(on_a);
    // The resumed turn on the new owner issues its call again with a new id.
    let _resumed = w.register_live(&b, &turn);
    let new_call = b.live.open_call(&turn).unwrap();
    let new = w.mint_turn_token_for_call(&turn, None, &new_call.cid().to_string());
    for addr in [a.addr, b.addr] {
        let r = messages(addr, &old).await;
        assert_eq!(
            (r.status, r.code().as_str()),
            (401, "call_ended"),
            "the old call's id is not in the new owner's set: {}",
            r.text
        );
        let r = messages(addr, &new).await;
        assert_eq!(
            r.status, 200,
            "the resumed turn's new call works: {}",
            r.text
        );
    }
    drop(old_call);
}
