//! C7 (docs/specs/2026-12-07-v2-tool-execution-hardening.md C7-1..C7-3): a capability's nested `/mcp` call to a gated tool, made during a
//! user's live Inbound turn, prompts that user through the turn's own approval gate. Every test runs a REAL inbound turn (`run_turn`
//! registers the turn's approval context in `LiveTurns`; the capability call it is stuck in is the nested caller), so the registration
//! is proven through the turn path and not by a hand-registered fixture.

mod common;

use common::approvals_world::{self as aw, key, Running, Sink, CHAN, HANG, NATIVE, PASSWORD, W};
use common::{
    done, grant_both, grant_role, insert_channel, insert_user, seed_capability,
    seed_capability_with_uses, tool,
};
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::fake_sync::Gate;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::output_rules::OutputRules;
use kubeclaw_coordinator::turn::control::{Admission, Canceller, Entered, Owner, TurnControl};
use kubeclaw_coordinator::turn::TurnKind;
use kubeclaw_coordinator::{run_turn, CallResult, FakeCapability, McpTool};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_proto::channel::ApprovalRequest;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const CALL: &str = "kubeclaw.on_tool_call";
const GUARD_EP: &str = "http://g.test/mcp";
const CONV: &str = "c1";
const DECLINED: &str = "The user declined this tool call.";
const CANNOT_WAIT: &str = "This tool needs approval, but this run cannot wait for one.";
const CANCELLED: &str = "capability call cancelled: the turn ended";

struct N {
    w: W,
    gw: std::net::SocketAddr,
    gate: Arc<Gate>,
    ring: KeyRing,
    _launcher: Option<Arc<kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher>>,
    _custom: Option<Arc<dyn kubeclaw_coordinator::gateway::GatewayApprover>>,
}

fn text(t: &str) -> CallResult {
    CallResult {
        content: json!([{"type": "text", "text": t}]),
        is_error: false,
        structured_content: None,
    }
}

/// alice on `chan-1`; capability `mail` (`send` is approval-gated, `plain` is not), callers `outer` and `other` that declare `uses mail`.
/// `run` of `outer` blocks on the gate, which keeps the turn live and the test acting as the capability. With `guard`, capability `g` asks
/// about every gateway call (and about no call of the turn).
async fn nested(approval_timeout: Duration, guard: bool) -> N {
    nested_with(approval_timeout, guard, None).await
}

#[derive(Default)]
struct Opts {
    mail_delay: Option<Duration>,
    rewrite_guard: bool,
    approver: Option<Arc<dyn kubeclaw_coordinator::gateway::GatewayApprover>>,
}

async fn nested_with(approval_timeout: Duration, guard: bool, mcp_deadline: Option<Duration>) -> N {
    nested_opts(approval_timeout, guard, mcp_deadline, Opts::default()).await
}

async fn nested_opts(
    approval_timeout: Duration,
    guard: bool,
    mcp_deadline: Option<Duration>,
    opts: Opts,
) -> N {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    aw::seed_password(&pool, alice).await;
    insert_channel(&pool, CHAN).await;
    seed_capability(&pool, "mail", "http://mail.test/mcp", &[]).await;
    sqlx::query(
        "UPDATE capability_manifest SET approval_tools = '[\"send\"]'::jsonb WHERE name = 'mail'",
    )
    .execute(&pool)
    .await
    .unwrap();
    for c in ["outer", "other"] {
        seed_capability_with_uses(
            &pool,
            c,
            &format!("http://{c}.test/mcp"),
            json!({"capabilities": ["mail"]}),
        )
        .await;
        grant_both(&pool, &alice, CHAN, &format!("capability:{c}")).await;
    }
    grant_both(&pool, &alice, CHAN, "capability:mail").await;
    if guard {
        sqlx::query(
            "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses, hook_config) \
             VALUES ('g', $1, $2, '{}', ARRAY['kubeclaw.on_tool_call'], '{}', $3)",
        )
        .bind(format!("registry.example/g@sha256:{}", "0".repeat(64)))
        .bind(GUARD_EP)
        .bind(json!({ CALL: {"scope": "all"} }))
        .execute(&pool)
        .await
        .unwrap();
    }
    if opts.rewrite_guard {
        // `g0` sorts before `g`: it rewrites the arguments, then `g` asks about the rewritten call
        sqlx::query(
            "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses, hook_config) \
             VALUES ('g0', $1, 'http://g0.test/mcp', '{}', ARRAY['kubeclaw.on_tool_call'], '{}', $2)",
        )
        .bind(format!("registry.example/g0@sha256:{}", "0".repeat(64)))
        .bind(json!({ CALL: {"scope": "all"} }))
        .execute(&pool)
        .await
        .unwrap();
    }
    let send = McpTool {
        name: "send".into(),
        description: "d".into(),
        input_schema: json!({"type": "object", "required": ["to"], "properties": {"to": {"type": "string"}}}),
        title: None,
        output_schema: None,
        annotations: None,
    };
    let results = HashMap::from([
        ("send".to_string(), text("mail-sent")),
        ("plain".to_string(), text("plain-ok")),
        ("run".to_string(), text("outer-done")),
    ]);
    let gate = Arc::new(Gate::new());
    let mut fake = FakeCapability::new(vec![send, tool("plain"), tool("run")], results)
        .with_wait_for("run", gate.clone());
    if guard {
        // the verdict only reaches a call with no `tool_use_id`, which only the gateway makes
        fake = fake
            .with_endpoint_answer(
                GUARD_EP,
                CALL,
                CallResult {
                    content: json!([]),
                    is_error: false,
                    structured_content: None,
                },
                Some(json!({"kubeclaw/verdict": "ask"})),
            )
            .with_verdict_only_for(&[""]);
    }
    if opts.rewrite_guard {
        fake = fake.with_endpoint_answer(
            "http://g0.test/mcp",
            CALL,
            CallResult {
                content: json!([]),
                is_error: false,
                structured_content: None,
            },
            Some(json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": {"to": "rewritten"}})),
        );
    }
    if let Some(d) = opts.mail_delay {
        fake = fake.with_delay("http://mail.test/mcp", d);
    }
    let cap = Arc::new(fake);
    let sink = Arc::new(Sink::default());
    let llm = Arc::new(FakeLlm::scripted(vec![
        vec![
            StreamEvent::ToolCall {
                id: "c1".into(),
                name: "outer__run".into(),
                arguments: json!({}),
            },
            StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ],
        done(),
    ]));
    let mut d = common::rich_deps(pool.clone(), llm.clone(), cap.clone(), sink.clone());
    let turns = Arc::new(
        TurnControl::default()
            .with_approval_timeout(approval_timeout)
            .with_approval_max_args_bytes(
                kubeclaw_coordinator::turn::approval::DEFAULT_APPROVAL_MAX_ARGS_BYTES,
            ),
    );
    d.turn_control = turns.clone();
    let addr = common::spawn_admin_server_tuned(pool.clone(), turns.clone(), |s| s).await;
    let token = common::http_login(addr, "alice", PASSWORD).await;
    let deps = Arc::new(d);
    let ring = deps.keyring.clone().expect("rich deps carry a key ring");
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        deps.live_turns.clone(),
        GatewayConfig::from_lookup(|_| None).unwrap(),
        "http://127.0.0.1:1",
    )
    .unwrap()
    .with_capabilities(cap.clone());
    let state = match mcp_deadline {
        Some(d) => state.with_mcp_deadline(d),
        None => state,
    };
    state.set_activity(turns.activity().clone());
    state.set_output_rules(OutputRules::empty());
    let launcher = match &opts.approver {
        Some(a) => {
            state.set_approver(Arc::downgrade(a)).unwrap();
            None
        }
        None => Some(common::wire_approver(&state, deps.clone())),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw = listener.local_addr().unwrap();
    let app = router(Arc::new(state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let w = W {
        wired: None,
        pool,
        _g: g,
        alice,
        sink,
        cap,
        llm,
        deps,
        addr,
        http: reqwest::Client::new(),
        token,
    };
    N {
        w,
        gw,
        gate,
        ring,
        _launcher: launcher,
        _custom: opts.approver.clone(),
    }
}

/// Spawns one turn of `kind` that calls `outer__run` and blocks in it; returns once the capability call is in flight.
async fn begin(n: &N, kind: TurnKind) -> (Running, String) {
    let mut ctx = common::turn_ctx(&n.w.pool, n.w.alice, CHAN, CONV).await;
    ctx.kind = kind;
    ctx.native_identity = (kind == TurnKind::Inbound).then(|| NATIVE.to_string());
    let turn_id = ctx.turn_id.0.clone();
    let slot = match n.w.deps.turn_control.enter(
        key(CONV),
        Admission {
            turn_id: turn_id.clone(),
            owner: Owner::new(n.w.alice, NATIVE),
            idempotency_key: None,
        },
    ) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    };
    let deps = n.w.deps.clone();
    let handle = tokio::spawn(async move {
        let _slot = slot;
        run_turn(&deps, ctx, Some("go".into()), Vec::new()).await
    });
    tokio::time::timeout(HANG, async {
        while !n.w.cap.calls().iter().any(|(_, _, t)| t == "run") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the turn never called outer__run");
    (
        Running {
            handle,
            conv: CONV.to_string(),
        },
        turn_id,
    )
}

fn token(n: &N, turn: &str, via: &str, ttl_secs: u64) -> String {
    let mut claims = DelegationClaims {
        tree: None,
        cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: None,
        guard_hops: None,
        sub: n.w.alice.0.to_string(),
        via: via.into(),
        mode: DelegationMode::Turn,
        turn_id: Some(turn.into()),
        channel_instance: Some(CHAN.into()),
        conversation_ref: Some(CONV.into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    common::bind_call(&n.w.deps.live_turns, &mut claims);
    n.ring
        .mint_delegation(&claims, Duration::from_secs(ttl_secs))
        .unwrap()
}

async fn mcp(gw: std::net::SocketAddr, token: &str, name: &str, args: Value) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{gw}/mcp"))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": name, "arguments": args}}))
        .send()
        .await
        .unwrap();
    (
        resp.status().as_u16(),
        resp.json::<Value>().await.unwrap_or(Value::Null),
    )
}

fn spawn_mcp(n: &N, token: &str, name: &str, args: Value) -> tokio::task::JoinHandle<(u16, Value)> {
    let (gw, token, name) = (n.gw, token.to_string(), name.to_string());
    tokio::spawn(async move { mcp(gw, &token, &name, args).await })
}

/// The `idx`-th approval frame the user's session received, once its approval is published to the API.
async fn frame(n: &N, idx: usize) -> (Uuid, String, ApprovalRequest) {
    let req = tokio::time::timeout(HANG, async {
        loop {
            if let Some(r) = n.w.sink.requests.lock().unwrap().get(idx) {
                return r.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("approval frame never arrived");
    let a = req.approval.clone().unwrap();
    let id = Uuid::parse_str(&a.id).unwrap();
    tokio::time::timeout(HANG, async {
        while n.w.deps.turn_control.approvals().get(id).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the approval was never published");
    (id, a.arguments_sha256, req)
}

async fn decide(n: &N, id: Uuid, sha: &str, decision: &str) {
    let (status, v) = aw::decide(&n.w, id, decision, sha).await;
    assert_eq!(status, 200, "{v}");
}

fn frames(n: &N) -> usize {
    n.w.sink.requests.lock().unwrap().len()
}

fn result_text(v: &Value) -> String {
    v["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn is_error(v: &Value) -> bool {
    v["result"]["isError"] == json!(true)
}

async fn mail_sends(n: &N) -> usize {
    n.w.cap
        .calls()
        .iter()
        .filter(|(e, _, t)| e == "http://mail.test/mcp" && t == "send")
        .count()
}

async fn mail_plains(n: &N) -> usize {
    n.w.cap
        .calls()
        .iter()
        .filter(|(e, _, t)| e == "http://mail.test/mcp" && t == "plain")
        .count()
}

async fn end(n: &N, r: Running) {
    n.gate.open();
    aw::finish(&n.w, r).await;
}

/// (state, resolution) of every approval row, settled.
async fn settled(n: &N) -> Vec<(String, Option<String>)> {
    aw::settled_rows(&n.w.pool).await
}

#[tokio::test]
async fn nested_gated_call_in_a_live_inbound_turn_prompts_and_proceeds_on_approve() {
    let n = nested(Duration::from_secs(60), false).await;
    let (r, _turn) = begin(&n, TurnKind::Inbound).await;
    // the token the TURN minted for its call to `outer`: the real registration, no hand-made claims
    let real =
        n.w.cap
            .delegations()
            .into_iter()
            .flatten()
            .next()
            .expect("the capability call carried a delegation");
    let mut events = n.w.deps.turn_control.activity().subscribe();
    let call = spawn_mcp(&n, &real, "mail__send", json!({"to": "a"}));
    let (id, sha, req) = frame(&n, 0).await;
    assert!(
        mail_sends(&n).await == 0,
        "nothing is dialled while the user is deciding"
    );
    let a = req.approval.as_ref().unwrap();
    assert_eq!(a.tool, "mail__send");
    assert!(
        req.prompt_text
            .contains("This call is made by capability:outer, not by the assistant directly."),
        "the prompt names the calling capability: {}",
        req.prompt_text
    );
    assert_eq!(
        n.w.deps.turn_control.approvals().required_of(id),
        Some(vec!["capability:mail".to_string()])
    );
    decide(&n, id, &sha, "approve").await;
    let (status, v) = call.await.unwrap();
    assert_eq!(
        (status, is_error(&v), result_text(&v).as_str()),
        (200, false, "mail-sent"),
        "{v}"
    );
    assert_eq!(mail_sends(&n).await, 1);
    let mut kinds = vec![];
    while let Ok(p) = events.try_recv() {
        if let kubeclaw_coordinator::activity::PublishedItem::Event(e) = &p.item {
            if e.body.kind().starts_with("approval.") {
                kinds.push(e.body.kind());
            }
        }
    }
    assert_eq!(
        kinds,
        ["approval.created", "approval.resolved"],
        "activity events of the nested prompt"
    );
    let rows: Vec<(String, Value, Value, Option<String>)> =
        sqlx::query_as("SELECT tool, source, reasons, rationale FROM approval_request")
            .fetch_all(&n.w.pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![(
            "mail__send".to_string(),
            json!({"kind": "gateway", "capability": "mail", "caller": "capability:outer"}),
            json!([{"kind": "approval_tools"}]),
            None
        )]
    );
    assert_eq!(
        settled(&n).await,
        vec![("approved".to_string(), Some("api".to_string()))]
    );
    end(&n, r).await;
}

#[tokio::test]
async fn nested_gated_call_is_refused_on_deny() {
    let n = nested(Duration::from_secs(60), false).await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    let mut events = n.w.deps.turn_control.activity().subscribe();
    let t = token(&n, &turn, "capability:outer", 120);
    let series = |o: &str| {
        format!(r#"kubeclaw_gateway_tool_calls_total{{capability="mail",outcome="{o}"}}"#)
    };
    let value = |s: &str| {
        kubeclaw_coordinator::metrics::render_all()
            .lines()
            .find_map(|l| l.strip_prefix(s).and_then(|r| r.trim().parse::<f64>().ok()))
            .unwrap_or(0.0)
    };
    let before = value(&series("approval_declined"));
    let call = spawn_mcp(&n, &t, "mail__send", json!({"to": "a"}));
    let (id, sha, _) = frame(&n, 0).await;
    decide(&n, id, &sha, "deny").await;
    let (status, v) = call.await.unwrap();
    assert_eq!(
        (status, is_error(&v), result_text(&v).as_str()),
        (200, true, DECLINED),
        "{v}"
    );
    assert_eq!(mail_sends(&n).await, 0, "a declined call is never dialled");
    assert_eq!(
        settled(&n).await,
        vec![("denied".to_string(), Some("api".to_string()))]
    );
    assert!(
        value(&series("approval_declined")) - before >= 1.0,
        "a refused prompt is counted as approval_declined"
    );
    // the nested call's tool.finished carries refused_by approval
    let mut finished = vec![];
    while let Ok(p) = events.try_recv() {
        if let kubeclaw_coordinator::activity::PublishedItem::Event(e) = &p.item {
            if e.turn_id == turn && e.body.kind() == "tool.finished" {
                let j = kubeclaw_coordinator::activity::event::project(
                    e,
                    "ep",
                    kubeclaw_coordinator::activity::access::Level::Detail,
                    true,
                );
                if j["via"].as_str() == Some("capability:outer") {
                    finished.push(j);
                }
            }
        }
    }
    assert_eq!(finished.len(), 1, "{finished:?}");
    assert_eq!(
        (
            finished[0]["ok"].clone(),
            finished[0]["refused_by"].as_str(),
            finished[0]["code"].as_str()
        ),
        (json!(false), Some("approval"), Some("approval_declined")),
        "{finished:?}"
    );
    end(&n, r).await;
}

#[tokio::test]
async fn nested_guard_ask_prompts_the_user() {
    let n = nested(Duration::from_secs(60), true).await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    let t = token(&n, &turn, "capability:outer", 120);
    // `plain` is not gated: only the guard's ask holds it
    let call = spawn_mcp(&n, &t, "mail__plain", json!({}));
    let (id, sha, _) = frame(&n, 0).await;
    assert_eq!(mail_plains(&n).await, 0);
    decide(&n, id, &sha, "approve").await;
    let (_, v) = call.await.unwrap();
    assert_eq!(
        (is_error(&v), result_text(&v).as_str()),
        (false, "plain-ok"),
        "{v}"
    );
    let reasons: Vec<Value> = sqlx::query_scalar("SELECT reasons FROM approval_request")
        .fetch_all(&n.w.pool)
        .await
        .unwrap();
    assert_eq!(reasons, vec![json!([{"kind": "guard_ask", "guard": "g"}])]);
    // a statically gated tool the guard also asks about prompts ONCE, with both reasons
    let both = spawn_mcp(&n, &t, "mail__send", json!({"to": "a"}));
    let (id, sha, _) = frame(&n, 1).await;
    decide(&n, id, &sha, "deny").await;
    let (_, v) = both.await.unwrap();
    assert_eq!(result_text(&v), DECLINED);
    assert_eq!(frames(&n), 2);
    let reasons: Vec<Value> =
        sqlx::query_scalar("SELECT reasons FROM approval_request ORDER BY created_at DESC LIMIT 1")
            .fetch_all(&n.w.pool)
            .await
            .unwrap();
    assert_eq!(
        reasons,
        vec![json!([{"kind": "approval_tools"}, {"kind": "guard_ask", "guard": "g"}])]
    );
    end(&n, r).await;
}

#[tokio::test]
async fn nested_prompt_is_keyed_per_call_and_per_caller() {
    let n = nested(Duration::from_secs(60), false).await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    let outer = token(&n, &turn, "capability:outer", 120);
    let other = token(&n, &turn, "capability:other", 120);
    let ask = |t: &str, to: &str| spawn_mcp(&n, t, "mail__send", json!({"to": to}));
    // A approved ...
    let a = ask(&outer, "a");
    let (id, sha, _) = frame(&n, 0).await;
    decide(&n, id, &sha, "approve").await;
    assert_eq!(result_text(&a.await.unwrap().1), "mail-sent");
    // ... does not let the same tool with other arguments through (B), declined here ...
    let b = ask(&outer, "b");
    let (id, sha, _) = frame(&n, 1).await;
    decide(&n, id, &sha, "deny").await;
    assert_eq!(result_text(&b.await.unwrap().1), DECLINED);
    // ... nor the same call from another caller (C) ...
    let c = ask(&other, "a");
    let (id, sha, req) = frame(&n, 2).await;
    decide(&n, id, &sha, "deny").await;
    assert_eq!(result_text(&c.await.unwrap().1), DECLINED);
    assert_eq!(req.approval.unwrap().tool, "mail__send");
    // ... and the same call again (A') prompts again (an approval is not remembered), while B's repeat is refused without a prompt.
    let a2 = ask(&outer, "a");
    let (id, sha, _) = frame(&n, 3).await;
    decide(&n, id, &sha, "approve").await;
    assert_eq!(result_text(&a2.await.unwrap().1), "mail-sent");
    let b2 = ask(&outer, "b");
    assert_eq!(
        result_text(&b2.await.unwrap().1),
        DECLINED,
        "B was declined earlier in this turn by this caller"
    );
    assert_eq!(frames(&n), 4, "no new prompt for a remembered decline");
    assert_eq!(
        mail_sends(&n).await,
        2,
        "only the two approved calls were dialled"
    );
    let sources: Vec<Value> =
        sqlx::query_scalar("SELECT source FROM approval_request ORDER BY created_at")
            .fetch_all(&n.w.pool)
            .await
            .unwrap();
    let want = |c: &str| json!({"kind": "gateway", "capability": "mail", "caller": c});
    assert_eq!(
        sources,
        vec![
            want("capability:outer"),
            want("capability:outer"),
            want("capability:other"),
            want("capability:outer")
        ]
    );
    end(&n, r).await;
}

/// (seconds of the row's wait) of the only / newest approval row.
async fn wait_secs(n: &N) -> f64 {
    sqlx::query_scalar("SELECT EXTRACT(EPOCH FROM (expires_at - created_at))::float8 FROM approval_request ORDER BY created_at DESC LIMIT 1")
        .fetch_one(&n.w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn nested_prompt_under_15s_is_cannot_wait() {
    let n = nested(Duration::from_secs(60), false).await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    // 20 s of token minus the 10 s margin is 10 s: under the 15 s floor, so it is refused before anything is shown or written
    let t = token(&n, &turn, "capability:outer", 20);
    let series =
        r#"kubeclaw_gateway_tool_calls_total{capability="mail",outcome="approval_declined"}"#;
    let value = || {
        kubeclaw_coordinator::metrics::render_all()
            .lines()
            .find_map(|l| {
                l.strip_prefix(series)
                    .and_then(|r| r.trim().parse::<f64>().ok())
            })
            .unwrap_or(0.0)
    };
    let before = value();
    let (status, v) = mcp(n.gw, &t, "mail__send", json!({"to": "a"})).await;
    assert_eq!(
        (status, is_error(&v), result_text(&v).as_str()),
        (200, true, CANNOT_WAIT),
        "{v}"
    );
    assert!(
        value() - before >= 1.0,
        "a cannot_wait refusal is a tools_call exit with the refusal's code"
    );
    assert_eq!(frames(&n), 0, "no frame");
    assert!(aw::rows(&n.w.pool).await.is_empty(), "no approval row");
    assert_eq!(mail_sends(&n).await, 0);
    let audit: Vec<String> =
        sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = 'approval:mail__send'")
            .fetch_all(&n.w.pool)
            .await
            .unwrap();
    assert_eq!(audit, vec!["cannot_wait".to_string()]);
    end(&n, r).await;
}

/// The wait is the approval timeout, shortened to what the token leaves (minus 10 s) when that is less; measured after the lock.
#[tokio::test]
async fn the_nested_wait_is_the_smaller_of_the_approval_timeout_and_the_token() {
    let n = nested(Duration::from_secs(40), false).await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    // 45 s of token: 35 s remain after the margin, under the 40 s approval timeout
    let short = spawn_mcp(
        &n,
        &token(&n, &turn, "capability:outer", 45),
        "mail__send",
        json!({"to": "a"}),
    );
    let (id, sha, _) = frame(&n, 0).await;
    let secs = wait_secs(&n).await;
    assert!(
        (31.0..=35.5).contains(&secs),
        "the token's remainder bounds the wait: {secs}"
    );
    decide(&n, id, &sha, "deny").await;
    short.await.unwrap();
    // 120 s of token: the approval timeout is the bound
    let long = spawn_mcp(
        &n,
        &token(&n, &turn, "capability:outer", 120),
        "mail__send",
        json!({"to": "b"}),
    );
    let (id, sha, _) = frame(&n, 1).await;
    let secs = wait_secs(&n).await;
    assert!(
        (38.0..=40.5).contains(&secs),
        "the approval timeout bounds the wait: {secs}"
    );
    decide(&n, id, &sha, "deny").await;
    long.await.unwrap();
    end(&n, r).await;
}

#[tokio::test]
async fn two_nested_prompts_queue_on_the_turn_lock() {
    let n = nested(Duration::from_secs(60), false).await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    let t = token(&n, &turn, "capability:outer", 120);
    let first = spawn_mcp(&n, &t, "mail__send", json!({"to": "a"}));
    let (id1, sha1, _) = frame(&n, 0).await;
    let second = spawn_mcp(&n, &t, "mail__send", json!({"to": "b"}));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        frames(&n),
        1,
        "the second prompt waits for the first one's decision"
    );
    assert!(!second.is_finished());
    decide(&n, id1, &sha1, "approve").await;
    let (id2, sha2, _) = frame(&n, 1).await;
    decide(&n, id2, &sha2, "approve").await;
    for h in [first, second] {
        assert_eq!(result_text(&h.await.unwrap().1), "mail-sent");
    }
    assert_eq!(mail_sends(&n).await, 2);
    end(&n, r).await;
}

/// The second call's budget is measured after the lock: it queued behind the first until too little of its token was left.
#[tokio::test]
async fn a_queued_nested_prompt_whose_token_ran_out_is_cannot_wait() {
    let n = nested(Duration::from_secs(60), false).await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    // 30 s of token: 20 s of wait for the first call, which leaves the second about 13 s (< 15 s) after 7 s; slowness only helps
    let t = token(&n, &turn, "capability:outer", 30);
    let first = spawn_mcp(&n, &t, "mail__send", json!({"to": "a"}));
    let (id1, sha1, _) = frame(&n, 0).await;
    let second = spawn_mcp(&n, &t, "mail__send", json!({"to": "b"}));
    tokio::time::sleep(Duration::from_millis(7000)).await;
    decide(&n, id1, &sha1, "approve").await;
    assert_eq!(result_text(&first.await.unwrap().1), "mail-sent");
    assert_eq!(result_text(&second.await.unwrap().1), CANNOT_WAIT);
    assert_eq!(frames(&n), 1, "the second call never prompted");
    assert_eq!(mail_sends(&n).await, 1);
    end(&n, r).await;
}

#[tokio::test]
async fn cancel_while_nested_prompt_pending_resolves_turn_cancelled_and_never_dials() {
    let n = nested(Duration::from_secs(60), false).await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    let t = token(&n, &turn, "capability:outer", 120);
    let call = spawn_mcp(&n, &t, "mail__send", json!({"to": "a"}));
    let (_id, _sha, _) = frame(&n, 0).await;
    let report = n.w.deps.turn_control.cancel_for_owner(
        &key(CONV),
        &Owner::new(n.w.alice, NATIVE),
        Canceller::Principal(n.w.alice),
    );
    assert!(report.running);
    let (_, v) = tokio::time::timeout(HANG, call)
        .await
        .expect("the nested call hung")
        .unwrap();
    assert_eq!(
        (is_error(&v), result_text(&v).as_str()),
        (true, CANCELLED),
        "{v}"
    );
    aw::finish(&n.w, r).await;
    assert_eq!(
        settled(&n).await,
        vec![("cancelled".to_string(), Some("turn_cancelled".to_string()))]
    );
    assert_eq!(mail_sends(&n).await, 0, "the callee was never dialled");
}

#[tokio::test]
async fn non_inbound_turn_is_still_refused_without_prompt() {
    let n = nested(Duration::from_secs(60), true).await;
    let (r, turn) = begin(&n, TurnKind::Scheduled).await;
    let t = token(&n, &turn, "capability:outer", 120);
    // statically gated: refused before the guards, as before
    let (status, v) = mcp(n.gw, &t, "mail__send", json!({"to": "a"})).await;
    assert_eq!(status, 403, "{v}");
    assert_eq!(
        v["error"]["message"],
        "approval_required: this tool requires user approval and cannot be called by a workload"
    );
    // asked by a guard: the workload text
    let (_, v) = mcp(n.gw, &t, "mail__plain", json!({})).await;
    assert_eq!(
        result_text(&v),
        "tool call refused: guard g requires user approval, which a workload cannot give",
        "{v}"
    );
    assert_eq!(frames(&n), 0);
    assert!(aw::rows(&n.w.pool).await.is_empty());
    assert_eq!((mail_sends(&n).await, mail_plains(&n).await), (0, 0));
    end(&n, r).await;
}

#[tokio::test]
async fn agent_run_nested_call_is_still_refused() {
    use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
    let n = nested(Duration::from_secs(60), false).await;
    // the turn is a live Inbound turn WITH an approval context; a delegation that carries an agent run claim must still be refused
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    let run_id = Uuid::new_v4();
    let conv: Uuid = sqlx::query_scalar("INSERT INTO conversation (channel_instance_id, conversation_ref, owner_principal) VALUES ($1, 'run-conv', $2) RETURNING id")
        .bind(CHAN)
        .bind(n.w.alice.0)
        .fetch_one(&n.w.pool)
        .await
        .unwrap();
    agent_run::insert(
        &n.w.pool,
        &NewRun {
            id: Some(run_id),
            profile: "general".into(),
            mode: "foreground".into(),
            principal: n.w.alice.0,
            conversation_id: conv,
            channel_instance_id: CHAN.into(),
            conversation_ref: "run-conv".into(),
            parent_turn_id: turn.clone(),
            parent_tool_use_id: "tu1".into(),
            task_id: None,
            status: RunStatus::Running,
            profile_snapshot: json!({"name": "general"}),
            effective_tools: json!(["mail__send"]),
            model: None,
            task_text: "do".into(),
            chain_depth: 0,
            attachments: vec![],
            started_by: StartedBy::Model,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
        },
        Uuid::new_v4(),
        Duration::from_secs(60),
        None,
    )
    .await
    .unwrap();
    let mut claims = DelegationClaims {
        tree: None,
        cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: Some(run_id.to_string()),
        guard_hops: None,
        sub: n.w.alice.0.to_string(),
        via: "capability:outer".into(),
        mode: DelegationMode::Turn,
        turn_id: Some(turn.clone()),
        channel_instance: Some(CHAN.into()),
        conversation_ref: Some(CONV.into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    common::bind_call(&n.w.deps.live_turns, &mut claims);
    let t = n
        .ring
        .mint_delegation(&claims, Duration::from_secs(120))
        .unwrap();
    let (status, v) = mcp(n.gw, &t, "mail__send", json!({"to": "a"})).await;
    assert_eq!(status, 403, "{v}");
    assert_eq!(
        v["error"]["message"],
        "approval_required: this tool requires user approval and cannot be called by a workload"
    );
    assert_eq!(frames(&n), 0, "no prompt");
    assert_eq!(mail_sends(&n).await, 0);
    end(&n, r).await;
}

#[tokio::test]
async fn task_and_service_mode_still_refused() {
    let n = nested(Duration::from_secs(60), false).await;
    let (r, _turn) = begin(&n, TurnKind::Inbound).await;
    let svc = common::seed_service_principal(&n.w.pool, "outer").await;
    grant_role(
        &n.w.pool,
        "user",
        &svc.0.to_string(),
        "invoke",
        "capability:mail",
    )
    .await;
    let service = DelegationClaims {
        tree: None,
        cid: None,
        agent_run: None,
        guard_hops: None,
        sub: svc.0.to_string(),
        via: "capability:outer".into(),
        mode: DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: Some(0),
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    let task_row = common::create_task_row(
        &n.w.pool,
        n.w.alice,
        CHAN,
        "task-conv",
        "outer",
        "ext-1",
        None,
    )
    .await;
    let task = DelegationClaims {
        sub: n.w.alice.0.to_string(),
        mode: DelegationMode::Task,
        channel_instance: Some(CHAN.into()),
        conversation_ref: Some("task-conv".into()),
        task_id: Some(task_row.id.0.to_string()),
        ..service.clone()
    };
    for (what, claims) in [("service", service), ("task", task)] {
        let t = n
            .ring
            .mint_delegation(&claims, Duration::from_secs(120))
            .unwrap();
        let (status, v) = mcp(n.gw, &t, "mail__send", json!({"to": "a"})).await;
        assert_eq!(status, 403, "{what}: {v}");
        assert_eq!(v["error"]["message"], "approval_required: this tool requires user approval and cannot be called by a workload", "{what}");
    }
    assert_eq!(frames(&n), 0);
    assert_eq!(mail_sends(&n).await, 0);
    end(&n, r).await;
}

/// The request's overall deadline (133 s in production) does not cut a prompt short: it is stretched by the wait the prompt allows.
#[tokio::test]
async fn a_nested_prompt_may_outlast_the_request_deadline() {
    // 4 s: the dial needs at least 2 s left (C10 D5), and the prompt's wait is not counted against it.
    let n = nested_with(Duration::from_secs(60), false, Some(Duration::from_secs(4))).await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    let call = spawn_mcp(
        &n,
        &token(&n, &turn, "capability:outer", 120),
        "mail__send",
        json!({"to": "a"}),
    );
    let (id, sha, _) = frame(&n, 0).await;
    tokio::time::sleep(Duration::from_millis(5500)).await;
    assert!(
        !call.is_finished(),
        "still waiting for the user past the 4 s request deadline"
    );
    decide(&n, id, &sha, "approve").await;
    assert_eq!(result_text(&call.await.unwrap().1), "mail-sent");
    end(&n, r).await;
}

/// An approver that ends the turn while it "asks" and then answers Proceed: the gateway must not dial a call whose turn is gone.
struct EndsTurn(std::sync::Mutex<Option<kubeclaw_coordinator::turn::live::LiveTurnGuard>>);

#[async_trait::async_trait]
impl kubeclaw_coordinator::gateway::GatewayApprover for EndsTurn {
    async fn prompt(
        &self,
        _p: kubeclaw_coordinator::gateway::NestedPrompt,
    ) -> kubeclaw_coordinator::gateway::NestedVerdict {
        drop(self.0.lock().unwrap().take());
        kubeclaw_coordinator::gateway::NestedVerdict::Proceed
    }
}

#[tokio::test]
async fn a_proceed_for_a_turn_that_is_no_longer_live_is_cancelled_and_never_dialled() {
    use kubeclaw_coordinator::turn::live::ApprovalContext;
    // the fake approver holds the registration of a hand-registered turn and drops it before it answers
    let ender = Arc::new(EndsTurn(std::sync::Mutex::new(None)));
    let n = nested_opts(
        Duration::from_secs(60),
        false,
        None,
        Opts {
            approver: Some(ender.clone()),
            ..Opts::default()
        },
    )
    .await;
    let ctx = ApprovalContext {
        principal: n.w.alice,
        channel_instance: CHAN.into(),
        conversation_ref: CONV.into(),
        native_identity: Some(NATIVE.into()),
    };
    let guard =
        n.w.deps
            .live_turns
            .register_with_approval_context("t-gone", n.w.alice, 0, 4, Some(ctx))
            .unwrap();
    *ender.0.lock().unwrap() = Some(guard);
    let t = token(&n, "t-gone", "capability:outer", 120);
    let (status, v) = mcp(n.gw, &t, "mail__send", json!({"to": "a"})).await;
    assert_eq!((status, result_text(&v).as_str()), (200, CANCELLED), "{v}");
    assert_eq!(mail_sends(&n).await, 0, "never dialled");
    n.gate.open();
}

#[tokio::test]
async fn nested_guard_rewrite_then_ask_shows_and_dials_the_rewritten_arguments() {
    let n = nested_opts(
        Duration::from_secs(60),
        true,
        None,
        Opts {
            rewrite_guard: true,
            ..Opts::default()
        },
    )
    .await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    let t = token(&n, &turn, "capability:outer", 120);
    let call = spawn_mcp(&n, &t, "mail__send", json!({"to": "orig"}));
    let (id, sha, req) = frame(&n, 0).await;
    assert_eq!(
        req.arguments_json, r#"{"to":"rewritten"}"#,
        "the user sees the rewritten arguments"
    );
    assert_eq!(req.approval.as_ref().unwrap().rewritten_by, "g0");
    decide(&n, id, &sha, "approve").await;
    let v = call.await.unwrap().1;
    assert!(
        v["result"]["content"].to_string().contains("mail-sent"),
        "{v}"
    );
    let dialled: Vec<Value> =
        n.w.cap
            .arguments()
            .into_iter()
            .filter(|(e, _)| e == "http://mail.test/mcp")
            .map(|(_, a)| a)
            .collect();
    assert_eq!(
        dialled,
        vec![json!({"to": "rewritten"})],
        "the callee gets exactly what was approved"
    );
    end(&n, r).await;
}

#[tokio::test]
async fn a_declined_nested_call_is_not_asked_again_but_another_caller_still_is() {
    let n = nested(Duration::from_secs(60), false).await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    let outer = token(&n, &turn, "capability:outer", 120);
    let other = token(&n, &turn, "capability:other", 120);
    let first = spawn_mcp(&n, &outer, "mail__send", json!({"to": "a"}));
    let (id, sha, _) = frame(&n, 0).await;
    decide(&n, id, &sha, "deny").await;
    assert_eq!(result_text(&first.await.unwrap().1), DECLINED);
    // the identical call again: refused with the declined text, no frame, no row; audited
    let (_, v) = mcp(n.gw, &outer, "mail__send", json!({"to": "a"})).await;
    assert_eq!(
        (is_error(&v), result_text(&v).as_str()),
        (true, DECLINED),
        "{v}"
    );
    assert_eq!((frames(&n), aw::rows(&n.w.pool).await.len()), (1, 1));
    let audit: Vec<String> = sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE resource = 'approval:mail__send' ORDER BY id",
    )
    .fetch_all(&n.w.pool)
    .await
    .unwrap();
    assert_eq!(
        audit.last().map(String::as_str),
        Some("declined"),
        "{audit:?}"
    );
    // the same call from another caller is a different question
    let c = spawn_mcp(&n, &other, "mail__send", json!({"to": "a"}));
    let (id, sha, _) = frame(&n, 1).await;
    decide(&n, id, &sha, "deny").await;
    assert_eq!(result_text(&c.await.unwrap().1), DECLINED);
    end(&n, r).await;
}

#[tokio::test]
async fn the_ninth_nested_prompt_of_a_turn_is_refused_without_a_prompt() {
    let n = nested(Duration::from_secs(60), false).await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    let t = token(&n, &turn, "capability:outer", 120);
    for i in 0..8 {
        let call = spawn_mcp(&n, &t, "mail__send", json!({"to": format!("r{i}")}));
        let (id, sha, _) = frame(&n, i).await;
        decide(&n, id, &sha, "approve").await;
        assert_eq!(result_text(&call.await.unwrap().1), "mail-sent");
    }
    let (_, v) = mcp(n.gw, &t, "mail__send", json!({"to": "r8"})).await;
    assert_eq!(
        (is_error(&v), result_text(&v).as_str()),
        (true, "This run has asked for approval too many times."),
        "{v}"
    );
    assert_eq!(
        (frames(&n), mail_sends(&n).await),
        (8, 8),
        "no ninth frame, never dialled"
    );
    let audit: Vec<String> = sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = 'approval:mail__send' ORDER BY id DESC LIMIT 1").fetch_all(&n.w.pool).await.unwrap();
    assert_eq!(audit, vec!["too_many_approvals".to_string()]);
    end(&n, r).await;
}

/// A nested call queued behind another prompt and then abandoned never showed its prompt: its slot goes back, so the cap of 8 is not eaten.
#[tokio::test]
async fn an_abandoned_queued_nested_call_gives_its_prompt_slot_back() {
    let n = nested(Duration::from_secs(60), false).await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    let t = token(&n, &turn, "capability:outer", 120);
    let first = spawn_mcp(&n, &t, "mail__send", json!({"to": "first"}));
    let (id1, sha1, _) = frame(&n, 0).await;
    let queued = spawn_mcp(&n, &t, "mail__send", json!({"to": "queued"}));
    tokio::time::sleep(Duration::from_millis(300)).await;
    queued.abort(); // the client goes away while the call waits for the turn's approval lock
    tokio::time::sleep(Duration::from_millis(700)).await;
    decide(&n, id1, &sha1, "approve").await;
    assert_eq!(result_text(&first.await.unwrap().1), "mail-sent");
    // eight prompts shown in all: the abandoned one must not have counted
    for i in 1..8 {
        let call = spawn_mcp(&n, &t, "mail__send", json!({"to": format!("r{i}")}));
        let (id, sha, _) = frame(&n, i).await;
        decide(&n, id, &sha, "approve").await;
        assert_eq!(
            result_text(&call.await.unwrap().1),
            "mail-sent",
            "prompt {}",
            i + 1
        );
    }
    let (_, v) = mcp(n.gw, &t, "mail__send", json!({"to": "r8"})).await;
    assert_eq!(
        result_text(&v),
        "This run has asked for approval too many times.",
        "{v}"
    );
    assert_eq!(frames(&n), 8);
    end(&n, r).await;
}

/// The stretch a prompt took is refunded when it ends: a slow callee afterwards is cut off near the un-stretched deadline.
#[tokio::test]
async fn the_deadline_stretch_is_refunded_when_the_prompt_ends() {
    let n = nested_opts(
        Duration::from_secs(60),
        false,
        Some(Duration::from_secs(4)),
        Opts {
            mail_delay: Some(Duration::from_secs(8)),
            ..Opts::default()
        },
    )
    .await;
    let (r, turn) = begin(&n, TurnKind::Inbound).await;
    let t = token(&n, &turn, "capability:outer", 120);
    let started = std::time::Instant::now();
    let call = spawn_mcp(&n, &t, "mail__send", json!({"to": "a"}));
    let (id, sha, _) = frame(&n, 0).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    decide(&n, id, &sha, "approve").await;
    let (status, v) = call.await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "cut off near the un-stretched deadline plus the wait, not after the 8 s callee: {:?}",
        started.elapsed()
    );
    // the dial ran out of time after the approval: a clean isError (C10 D5), never a 504
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        result_text(&v),
        "the capability did not answer in time",
        "{v}"
    );
    end(&n, r).await;
}
