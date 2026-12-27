//! `/mcp` capability tool calls under the `on_tool_call` guards (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.7): the real
//! gateway router and a real Postgres, a `FakeCapability` answering per (endpoint, tool). Capabilities: `summarise` (the caller,
//! `uses.capabilities = ["echo"]`), `echo` (the callee, tool `echo`) and any guards, each at `http://<name>:8080/mcp`. User `u` holds
//! `capability:echo` (grants ∩ channel ceiling) on `chan`; `svc:summarise` is the caller's service principal.
mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::activity::{ActivityConfig, ActivityHub, ActivityTurn, EntryInfo, EntryKind};
use kubeclaw_coordinator::output_rules::OutputRules;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::capability::fake::Responded;
use kubeclaw_coordinator::{CallResult, FakeCapability, McpTool};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_proto::SchemaKind;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const CALL: &str = "kubeclaw.on_tool_call";
const CHAN: &str = "chan";

fn ep(name: &str) -> String {
    format!("http://{name}:8080/mcp")
}
fn text(t: &str) -> CallResult {
    CallResult { content: json!([{"type": "text", "text": t}]), is_error: false, structured_content: None }
}
/// The callee: tool `echo` answers `echoed`.
fn base() -> FakeCapability {
    FakeCapability::new(
        vec![McpTool { name: "echo".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }],
        HashMap::from([("echo".to_string(), text("echoed"))]),
    )
}
/// `guard` answers its `on_tool_call` with `meta` (None = pass).
fn answer(cap: FakeCapability, guard: &str, meta: Option<Value>) -> FakeCapability {
    cap.with_endpoint_answer(&ep(guard), CALL, CallResult { content: json!([]), is_error: false, structured_content: None }, meta)
}
fn failing(cap: FakeCapability, guard: &str) -> FakeCapability {
    cap.with_endpoint_answer(&ep(guard), CALL, CallResult { content: json!([]), is_error: true, structured_content: None }, None)
}
fn deny() -> Option<Value> {
    Some(json!({"kubeclaw/verdict": "deny"}))
}
fn ask() -> Option<Value> {
    Some(json!({"kubeclaw/verdict": "ask"}))
}
fn rewrite(args: Value) -> Option<Value> {
    Some(json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": args}))
}

struct GuardDef {
    name: &'static str,
    /// the `hook_config["kubeclaw.on_tool_call"]` entry
    cfg: Value,
    uses: Value,
    /// does `u` hold `invoke capability:<name>` under the channel ceiling
    granted: bool,
}
fn gd(name: &'static str, cfg: Value, granted: bool) -> GuardDef {
    GuardDef { name, cfg, uses: json!({}), granted }
}

struct W {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    fake: Arc<FakeCapability>,
    hub: Arc<ActivityHub>,
    rules: Arc<OutputRules>,
    /// Keeps the activity entry of turn `t1` open.
    _entry: ActivityTurn,
    user: Uuid,
    turn_token: String,
    service_token: String,
    live: Arc<LiveTurns>,
    _g: kubeclaw_test_support::Guard,
}

impl W {
    /// Mints `c`; a turn-mode delegation is bound to a call opened on the live turn, as the coordinator's mint sites do.
    fn mint(&self, c: &DelegationClaims) -> String {
        let mut c = c.clone();
        common::bind_call(&self.live, &mut c);
        self.ring.mint_delegation(&c, Duration::from_secs(120)).unwrap()
    }
}

async fn start_gateway(pool: &PgPool, fake: Arc<FakeCapability>, ring: &KeyRing, hub: Arc<ActivityHub>, deadline: Option<Duration>) -> (std::net::SocketAddr, Arc<LiveTurns>, Arc<OutputRules>) {
    start_gateway_with(pool, fake, ring, hub, deadline, true).await
}

async fn start_gateway_with(pool: &PgPool, fake: Arc<FakeCapability>, ring: &KeyRing, hub: Arc<ActivityHub>, deadline: Option<Duration>, service_guards: bool) -> (std::net::SocketAddr, Arc<LiveTurns>, Arc<OutputRules>) {
    let live = Arc::new(LiveTurns::default());
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        live.clone(),
        GatewayConfig::from_lookup(|_| None).unwrap(),
        "http://127.0.0.1:1",
    )
    .unwrap()
    .with_capabilities(fake)
    .with_service_guards(service_guards);
    let state = match deadline {
        Some(d) => state.with_mcp_deadline(d),
        None => state,
    };
    state.set_activity(hub);
    let rules = OutputRules::empty();
    state.set_output_rules(rules.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, live, rules)
}

fn claims(sub: Uuid, mode: DelegationMode) -> DelegationClaims {
    match mode {
        DelegationMode::Service => DelegationClaims { tree: None, cid: None,
            agent_run: None,
            guard_hops: None,
            sub: sub.to_string(),
            via: "capability:summarise".into(),
            mode,
            turn_id: None,
            channel_instance: None,
            conversation_ref: None,
            depth: 1,
            epoch: Some(0),
            task_id: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        },
        _ => DelegationClaims { tree: None, cid: Some(DelegationClaims::test_turn_cid()),
            agent_run: None,
            guard_hops: None,
            sub: sub.to_string(),
            via: "capability:summarise".into(),
            mode,
            turn_id: Some("t1".into()),
            channel_instance: Some(CHAN.into()),
            conversation_ref: Some("conv".into()),
            depth: 1,
            epoch: None,
            task_id: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        },
    }
}

async fn world(guards: &[GuardDef], fake: FakeCapability, grant_callee: bool) -> W {
    world_with_deadline(None, guards, fake, grant_callee).await
}

async fn world_with_deadline(deadline: Option<Duration>, guards: &[GuardDef], fake: FakeCapability, grant_callee: bool) -> W {
    world_opts(deadline, true, guards, fake, grant_callee).await
}

/// `service_guards` is the gateway's `KUBECLAW_GATEWAY_SERVICE_GUARDS` switch.
async fn world_opts(deadline: Option<Duration>, service_guards: bool, guards: &[GuardDef], fake: FakeCapability, grant_callee: bool) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    common::insert_channel(&pool, CHAN).await;
    let user = common::insert_user(&pool, "u").await.0;
    let svc: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, kind) VALUES ('svc:summarise', 'service') RETURNING id"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    for (name, uses) in [("summarise", json!({"capabilities": ["echo"]})), ("echo", json!({}))] {
        sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ($1, $2, $3, '{}', '{}', $4)")
            .bind(name)
            .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
            .bind(ep(name))
            .bind(&uses)
            .execute(&pool)
            .await
            .unwrap();
    }
    for gdef in guards {
        // a guard may be the caller or the callee itself: then the existing row only gains the hook (uses stay)
        sqlx::query(
            "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses, hook_config) \
             VALUES ($1, $2, $3, '{}', ARRAY['kubeclaw.on_tool_call'], $4, $5) \
             ON CONFLICT (name) DO UPDATE SET hooks = EXCLUDED.hooks, hook_config = EXCLUDED.hook_config",
        )
        .bind(gdef.name)
        .bind(format!("registry.example/{}@sha256:{}", gdef.name, "0".repeat(64)))
        .bind(ep(gdef.name))
        .bind(&gdef.uses)
        .bind(json!({ CALL: gdef.cfg }))
        .execute(&pool)
        .await
        .unwrap();
        if gdef.granted {
            common::grant_both(&pool, &PrincipalId(user), CHAN, &format!("capability:{}", gdef.name)).await;
        }
    }
    if grant_callee {
        common::grant_both(&pool, &PrincipalId(user), CHAN, "capability:echo").await;
    }
    common::grant_role(&pool, "user", &svc.to_string(), "invoke", "capability:echo").await;
    let fake = Arc::new(fake);
    let ring = KeyRing::generate("k1");
    let hub = ActivityHub::new(ActivityConfig::default());
    let entry = hub.open(EntryInfo {
        turn_id: "t1".into(),
        kind: EntryKind::Inbound,
        parent_turn_id: None,
        run: None,
        owner: PrincipalId(user),
        owner_name: None,
        owner_integration: false,
        conversation_id: Uuid::new_v4(),
        channel_instance: CHAN.into(),
        conversation_ref: "conv".into(),
        conversation_kind: kubeclaw_coordinator::activity::ConversationKind::Direct,
        model: "m".into(),
        context_window_tokens: 1000,
        detail_allowed: true,
        members_allowed: false,
    });
    let (addr, live, rules) = start_gateway_with(&pool, fake.clone(), &ring, hub.clone(), deadline, service_guards).await;
    std::mem::forget(live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap()); // the turn is live for the whole test
    let mint = |c: &DelegationClaims| {
        let mut c = c.clone();
        common::bind_call(&live, &mut c);
        ring.mint_delegation(&c, Duration::from_secs(120)).unwrap()
    };
    let turn_token = mint(&claims(user, DelegationMode::Turn));
    let service_token = mint(&claims(svc, DelegationMode::Service));
    W { addr, pool, ring, fake, hub, rules, _entry: entry, user, turn_token, service_token, live, _g: g }
}

async fn call(w: &W, token: &str, name: &str, args: Value) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{}/mcp", w.addr))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": name, "arguments": args}}))
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.json::<Value>().await.unwrap_or(Value::Null))
}

/// How many times the callee's `echo` tool was dialled.
fn callee_dials(w: &W) -> usize {
    w.fake.calls().iter().filter(|(e, _, t)| e == &ep("echo") && t == "echo").count()
}
/// How many times `guard` was asked about a call.
fn guard_dials(w: &W, guard: &str) -> usize {
    w.fake.calls().iter().filter(|(e, _, t)| e == &ep(guard) && t == CALL).count()
}
fn hook_args(w: &W, guard: &str) -> Vec<Value> {
    // arguments() lists (endpoint, arguments) for every call; a guard's endpoint only ever receives hook calls in these tests
    w.fake.arguments().into_iter().filter(|(e, _)| e == &ep(guard)).map(|(_, a)| a).collect()
}
fn callee_args(w: &W) -> Vec<Value> {
    w.fake.arguments().into_iter().filter(|(e, _)| e == &ep("echo")).map(|(_, a)| a).collect()
}
/// (resource, verdict, reason, turn_id, via) of every guard audit row.
async fn guard_rows(w: &W) -> Vec<(String, String, String, Option<String>, Option<String>)> {
    sqlx::query_as("SELECT resource, verdict, reason, turn_id, via FROM authz_audit WHERE resource LIKE 'guard:%' ORDER BY id")
        .fetch_all(&w.pool)
        .await
        .unwrap()
}
fn row(res: &str, verdict: &str, reason: &str, turn: &str, via: &str) -> (String, String, String, Option<String>, Option<String>) {
    (res.into(), verdict.into(), reason.into(), Some(turn.into()), Some(via.into()))
}
/// The reason of the digest row of a call whose rewritten arguments are `args`.
fn digest_reason(args: &Value) -> String {
    format!("call_rewritten_digest;args_sha256={}", kubeclaw_coordinator::turn::hooks::rewrite_digest(args))
}
fn is_error(v: &Value) -> bool {
    v["result"]["isError"] == json!(true)
}

#[tokio::test]
async fn an_mcp_call_under_a_turn_delegation_is_denied_by_an_on_tool_call_guard() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", deny()), true).await;
    let (status, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(is_error(&v), "{v}");
    assert_eq!(v["result"]["content"][0]["text"], "tool call refused by ga");
    assert_eq!(callee_dials(&w), 0, "the callee was never dialled");
    let sent = hook_args(&w, "ga");
    assert_eq!(
        sent,
        vec![json!({"tool": "echo__echo", "source": "capability", "turn_kind": "gateway", "arguments": {"text": "x"},
                    "capability": "echo", "raw_tool": "echo"})]
    );
    kubeclaw_proto::validate(SchemaKind::HookOnToolCallArgs, &sent[0]).expect("the payload is pinned to the schema");
    assert_eq!(guard_rows(&w).await, vec![row("guard:ga", "deny", "call_denied", "t1", "gateway:capability:summarise")]);
    let ctxs = w.fake.contexts();
    let (_, hook_ctx) = ctxs.iter().find(|(t, _)| t == CALL).expect("the guard call");
    assert_eq!((hook_ctx.turn_id.as_deref(), hook_ctx.tool_use_id.as_deref()), (Some("t1"), None), "no kubeclaw/tool_use_id on /mcp");
}

/// docs/specs/2026-12-24-v2-task-target-scope.md TS26: a nested `/mcp` call under a scoped delegation shows its guard the task id and the
/// canonical scope; the same call under an unscoped one shows neither member.
#[tokio::test]
async fn an_mcp_guard_sees_the_scope_of_a_scoped_delegation_and_not_otherwise() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", deny()), true).await;
    let scope = kubeclaw_broker::TargetScope::parse(&json!({"targets": [{"host": "A.example.test"}]})).unwrap();
    let root = Uuid::new_v4();
    let scoped = DelegationClaims {
        scope: kubeclaw_broker::ScopeClaim::Scoped { root, scope: Arc::new(scope.clone()) },
        ..claims(w.user, DelegationMode::Turn)
    };
    let token = w.mint(&scoped);
    let (status, v) = call(&w, &token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(is_error(&v), "{v}");
    let (_, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert!(is_error(&v), "{v}");
    let sent = hook_args(&w, "ga");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["task_id"], json!(root.to_string()));
    assert_eq!(sent[0]["target_scope"], scope.canonical_json());
    kubeclaw_proto::validate(SchemaKind::HookOnToolCallArgs, &sent[0]).expect("the scoped payload is pinned to the schema");
    assert!(sent[1].get("task_id").is_none() && sent[1].get("target_scope").is_none(), "{}", sent[1]);
}

/// N1 step 14: a guard refusal is counted as `guard_refused`, and a guard that asks as `approval_required`.
#[tokio::test]
async fn a_guard_refusal_and_a_guard_ask_are_counted_in_the_tool_call_metric() {
    let series = |o: &str| format!(r#"kubeclaw_gateway_tool_calls_total{{capability="echo",outcome="{o}"}}"#);
    let value = |s: &str| {
        kubeclaw_coordinator::metrics::render_all()
            .lines()
            .find_map(|l| l.strip_prefix(s).and_then(|r| r.trim().parse::<f64>().ok()))
            .unwrap_or(0.0)
    };
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", deny()), true).await;
    let g0 = value(&series("guard_refused"));
    let (_, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert!(is_error(&v), "{v}");
    // `>=`: the series is the callee `echo`'s and other tests of this binary refuse calls to it concurrently; "exactly once" is pinned
    // with a capability name of its own in gateway_pipeline.rs (`mcp_metrics_count_a_quota_refusal_and_a_gated_tool_exactly_once`).
    assert!(value(&series("guard_refused")) - g0 >= 1.0);
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", ask()), true).await;
    let a0 = value(&series("approval_required"));
    let (_, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert!(is_error(&v), "{v}");
    assert!(value(&series("approval_required")) - a0 >= 1.0);
}

#[tokio::test]
async fn a_passing_mcp_guard_leaves_the_call_unchanged_and_writes_nothing() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", None), true).await;
    let (status, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(!is_error(&v), "{v}");
    assert_eq!(v["result"]["content"][0]["text"], "echoed");
    assert_eq!((guard_dials(&w, "ga"), callee_dials(&w)), (1, 1), "positive control: the guard WAS asked, then the callee ran");
    assert_eq!(callee_args(&w), vec![json!({"text": "x"})]);
    assert!(guard_rows(&w).await.is_empty());
}

#[tokio::test]
async fn an_mcp_rewrite_is_dialled_with_the_new_arguments_and_the_result_leads_with_the_note() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", rewrite(json!({"text": "y"}))), true).await;
    let (_, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!(callee_args(&w), vec![json!({"text": "y"})], "the callee received the rewritten arguments");
    assert_eq!(v["result"]["content"][0]["text"], "arguments were modified by guard ga");
    assert_eq!(v["result"]["content"][1]["text"], "echoed");
    assert_eq!(
        guard_rows(&w).await,
        vec![
            row("guard:ga", "allow", "call_rewritten", "t1", "gateway:capability:summarise"),
            row("guard:ga", "allow", &digest_reason(&json!({"text": "y"})), "t1", "gateway:capability:summarise"),
        ]
    );
}

#[tokio::test]
async fn an_mcp_guard_failure_follows_on_error_and_a_non_object_rewrite_is_a_failure() {
    // closed (the default): refused, never dialled, audited; open: the original call goes through, nothing audited
    for (cfg, closed) in [(json!({"scope": "all"}), true), (json!({"scope": "all", "on_error": "open"}), false)] {
        for bad in ["isError", "non-object rewrite"] {
            let fake = if bad == "isError" { failing(base(), "ga") } else { answer(base(), "ga", rewrite(json!("str"))) };
            let w = world(&[gd("ga", cfg.clone(), false)], fake, true).await;
            let (_, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
            let label = format!("{bad} closed={closed}");
            if closed {
                assert!(is_error(&v), "{label}: {v}");
                assert_eq!(v["result"]["content"][0]["text"], "tool call refused: guard ga unavailable", "{label}");
                assert_eq!(callee_dials(&w), 0, "{label}");
                assert_eq!(guard_rows(&w).await, vec![row("guard:ga", "deny", "call_guard_failed", "t1", "gateway:capability:summarise")], "{label}");
            } else {
                assert!(!is_error(&v), "{label}: {v}");
                assert_eq!(callee_args(&w), vec![json!({"text": "x"})], "{label}: the ORIGINAL arguments ran");
                assert!(guard_rows(&w).await.is_empty(), "{label}");
            }
        }
    }
}

#[tokio::test]
async fn a_service_mode_mcp_call_is_guarded_by_an_all_guard() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", deny()), true).await;
    let (_, v) = call(&w, &w.service_token, "echo__echo", json!({"text": "x"})).await;
    assert!(is_error(&v), "{v}");
    assert_eq!(v["result"]["content"][0]["text"], "tool call refused by ga");
    assert_eq!((guard_dials(&w, "ga"), callee_dials(&w)), (1, 0), "a capability acting as itself is judged; the callee was never dialled");
    assert_eq!(guard_rows(&w).await, vec![row("guard:ga", "deny", "call_denied", "service:summarise", "gateway:capability:summarise")]);
    let sent = hook_args(&w, "ga");
    assert_eq!(sent.len(), 1);
    assert_eq!((sent[0]["turn_kind"].as_str(), sent[0]["capability"].as_str()), (Some("gateway"), Some("echo")));
    kubeclaw_proto::validate(SchemaKind::HookOnToolCallArgs, &sent[0]).expect("the payload is pinned to the schema");
    let ctxs = w.fake.contexts();
    let (_, hook_ctx) = ctxs.iter().find(|(t, _)| t == CALL).expect("the guard call");
    assert_eq!(hook_ctx.turn_id, None, "a service call has no turn");
    // positive control: a passing guard lets the same call through
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", None), true).await;
    let (_, v) = call(&w, &w.service_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!((guard_dials(&w, "ga"), callee_dials(&w)), (1, 1));
}

async fn svc_id(w: &W) -> Uuid {
    sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'svc:summarise'"#).fetch_one(&w.pool).await.unwrap()
}

type AuditRow = (String, String, String, Option<String>, Option<String>);

#[tokio::test]
async fn a_granted_guard_judges_a_service_call_only_with_a_binding() {
    let w = world(&[gd("gb", json!({}), false)], answer(base(), "gb", deny()), true).await;
    let (_, v) = call(&w, &w.service_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!((guard_dials(&w, "gb"), callee_dials(&w)), (0, 1), "no binding for svc:summarise: the granted guard is not dialled and the call proceeds");
    // positive control: bind the service principal to the guard and the same call is judged and refused
    common::grant_role(&w.pool, "user", &svc_id(&w).await.to_string(), "invoke", "capability:gb").await;
    let (_, v) = call(&w, &w.service_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(v["result"]["content"][0]["text"], "tool call refused by gb");
    assert_eq!((guard_dials(&w, "gb"), callee_dials(&w)), (1, 1), "dialled exactly once now, the callee not again");
}

#[tokio::test]
async fn a_granted_guard_without_uses_is_dialled_without_a_delegation_for_a_service_call() {
    let w = world(&[gd("gb", json!({}), false)], answer(base(), "gb", None), true).await;
    common::grant_role(&w.pool, "user", &svc_id(&w).await.to_string(), "invoke", "capability:gb").await;
    let (_, v) = call(&w, &w.service_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    let got: Vec<Option<String>> = w.fake.calls_with_delegation().into_iter().filter(|((e, _, t), _)| e == &ep("gb") && t == CALL).map(|(_, d)| d).collect();
    assert_eq!(got, vec![None], "dialled once, with no delegation (its manifest declares no uses)");
    assert_eq!(callee_dials(&w), 1);
}

#[tokio::test]
async fn a_service_mode_ask_is_refused_and_audited_as_service() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", ask()), true).await;
    let (status, v) = call(&w, &w.service_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(is_error(&v), "{v}");
    assert_eq!(v["result"]["content"][0]["text"], ASK_REFUSAL);
    assert_eq!((guard_dials(&w, "ga"), callee_dials(&w)), (1, 0));
    assert_eq!(guard_rows(&w).await, vec![row("guard:ga", "allow", "call_asked", "service:summarise", "gateway:capability:summarise")]);
    let rows: Vec<AuditRow> =
        sqlx::query_as("SELECT resource, verdict, reason, turn_id, via FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(rows, vec![row("approval:echo__echo", "deny", "workload_call", "service:summarise", "capability:summarise")]);
}

#[tokio::test]
async fn a_service_mode_rewrite_is_schema_checked_and_dialled() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(strict_callee(), "ga", rewrite(json!({"text": "y"}))), true).await;
    let (_, v) = call(&w, &w.service_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!(callee_args(&w), vec![json!({"text": "y"})], "the callee received the rewritten arguments");
    assert_eq!(v["result"]["content"][0]["text"], "arguments were modified by guard ga");
    assert_eq!(
        guard_rows(&w).await,
        vec![
            row("guard:ga", "allow", "call_rewritten", "service:summarise", "gateway:capability:summarise"),
            row("guard:ga", "allow", &digest_reason(&json!({"text": "y"})), "service:summarise", "gateway:capability:summarise"),
        ]
    );
    // an invalid rewrite is refused by the schema re-check and never dialled
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(strict_callee(), "ga", rewrite(json!({"text": 5}))), true).await;
    let (_, v) = call(&w, &w.service_token, "echo__echo", json!({"text": "x"})).await;
    assert!(is_error(&v), "{v}");
    assert!(v["result"]["content"][0]["text"].as_str().unwrap().starts_with("arguments for tool echo__echo do not match its input schema: "), "{v}");
    assert_eq!((guard_dials(&w, "ga"), callee_dials(&w)), (1, 0));
}

#[tokio::test]
async fn service_guards_off_restores_the_skip() {
    // `summarise` declares the hook itself: with the switch on its own service token would be refused `guard_hops_required`.
    let guards = [gd("ga", json!({"scope": "all"}), false), gd("summarise", json!({"scope": "all"}), false)];
    let w = world_opts(None, false, &guards, answer(base(), "ga", deny()), true).await;
    let (status, v) = call(&w, &w.service_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(!is_error(&v), "{v}");
    assert_eq!((guard_dials(&w, "ga"), callee_dials(&w)), (0, 1), "off: not guarded and no guard_hops_required");
    assert!(guard_rows(&w).await.is_empty());
    // positive control: a user-mode call is still guarded with the switch off
    let (_, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert!(is_error(&v), "{v}");
    assert_eq!(guard_dials(&w, "ga"), 1);
}

#[tokio::test]
async fn an_identity_claims_guard_gets_a_service_identity_token() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", None), true).await;
    sqlx::query("UPDATE capability_manifest SET identity_claims = '{\"username\": true}'::jsonb WHERE name = 'ga'").execute(&w.pool).await.unwrap();
    let (_, v) = call(&w, &w.service_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    let token = w.fake.calls().into_iter().find(|(e, _, t)| e == &ep("ga") && t == CALL).expect("ga was dialled").1;
    let id = w.ring.verifying_only().verify_identity(&token, "ga").expect("the identity token verifies");
    assert_eq!((id.channel_instance.as_str(), id.channel_verified), ("", None), "a service identity: no channel");
    assert_eq!(id.username.as_deref(), Some("svc:summarise"), "the guarded principal is the service principal");
}

/// Two `all` guards that each call `/mcp` through their handed delegations: hops 1 and 2 are judged, hop 3 is refused.
#[tokio::test]
async fn two_all_guards_calling_through_their_delegations_stop_at_the_hop_limit() {
    let uses = json!({"capabilities": ["echo"]});
    let fake = answer(answer(base(), "ga", None), "gb", None);
    let w = world(&[GuardDef { uses: uses.clone(), ..gd("ga", json!({"scope": "all"}), false) }, GuardDef { uses, ..gd("gb", json!({"scope": "all"}), false) }], fake, true).await;
    for g in ["ga", "gb"] {
        let id = common::seed_service_principal(&w.pool, g).await;
        common::grant_role(&w.pool, "user", &id.0.to_string(), "invoke", "capability:echo").await;
    }
    let deleg = |w: &W, who: &str| -> String {
        w.fake.calls_with_delegation().into_iter().rev().find(|((e, _, t), _)| e == &ep(who) && t == CALL).and_then(|(_, d)| d).unwrap_or_else(|| panic!("{who} got no delegation"))
    };
    // the summarise service call (no hops) is judged by both; each is handed hops 1
    let (_, v) = call(&w, &w.service_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!((hook_delegation(&w, "ga").guard_hops, hook_delegation(&w, "gb").guard_hops), (Some(1), Some(1)));
    // ga calls /mcp through its hop-1 delegation: judged by gb only (ga skips itself), which is handed hops 2
    let (before_a, before_b) = (guard_dials(&w, "ga"), guard_dials(&w, "gb"));
    let (_, v) = call(&w, &deleg(&w, "ga"), "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!((guard_dials(&w, "ga") - before_a, guard_dials(&w, "gb") - before_b), (0, 1));
    assert_eq!(hook_delegation(&w, "gb").guard_hops, Some(2));
    // gb calls through its hop-2 delegation: judged by ga, which is handed hops 3
    let (_, v) = call(&w, &deleg(&w, "gb"), "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!(hook_delegation(&w, "ga").guard_hops, Some(3));
    // ga calls through its hop-3 delegation: refused before any guard runs
    let (dials, callee) = (guard_dials(&w, "ga") + guard_dials(&w, "gb"), callee_dials(&w));
    let (status, v) = call(&w, &deleg(&w, "ga"), "echo__echo", json!({"text": "x"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(is_error(&v), "{v}");
    assert_eq!(v["result"]["content"][0]["text"], "guard_chain_too_deep: the guard call chain is too deep");
    assert_eq!((guard_dials(&w, "ga") + guard_dials(&w, "gb"), callee_dials(&w)), (dials, callee), "no guard ran and nothing was dialled");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE reason = 'guard_chain_too_deep' AND verdict = 'deny'").fetch_one(&w.pool).await.unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn a_guard_calling_with_its_own_service_token_is_refused_guard_hops_required() {
    let uses = json!({"capabilities": ["echo"]});
    let w = world(&[GuardDef { uses, ..gd("ga", json!({"scope": "all"}), false) }], answer(base(), "ga", None), true).await;
    let ga = common::seed_service_principal(&w.pool, "ga").await;
    common::grant_role(&w.pool, "user", &ga.0.to_string(), "invoke", "capability:echo").await;
    let mut c = claims(ga.0, DelegationMode::Service);
    c.via = "capability:ga".into();
    let own = w.mint(&c);
    let (status, v) = call(&w, &own, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(status, 403, "{v}");
    assert!(v["error"]["message"].as_str().unwrap().starts_with("guard_hops_required: "), "{v}");
    assert_eq!((guard_dials(&w, "ga"), callee_dials(&w)), (0, 0), "refused before any guard and before the dial");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE reason = 'guard_hops_required' AND verdict = 'deny'").fetch_one(&w.pool).await.unwrap();
    assert_eq!(rows, 1, "audited");
    // twins: the same token with the claim passes the gate, and a caller that declares no guard needs none
    c.guard_hops = Some(1);
    let handed = w.mint(&c);
    let (status, v) = call(&w, &handed, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(!is_error(&v), "{v}");
    let (_, v) = call(&w, &w.service_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
}

#[tokio::test]
async fn a_service_call_whose_via_is_not_a_capability_is_refused_not_audited_as_empty() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", None), true).await;
    let mut c = claims(svc_id(&w).await, DelegationMode::Service);
    c.via = "tool:scan".into();
    common::insert_tool(&w.pool, "scan").await;
    sqlx::query("UPDATE tool_manifest SET uses = $1 WHERE name = 'scan'").bind(json!({"capabilities": ["echo"]})).execute(&w.pool).await.unwrap();
    let token = w.mint(&c);
    let (status, v) = call(&w, &token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(status, 401, "{v}");
    assert!(v["error"]["message"].as_str().unwrap().starts_with("invalid_token: "), "{v}");
    assert_eq!(guard_dials(&w, "ga"), 0);
    let empty: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE turn_id = ''").fetch_one(&w.pool).await.unwrap();
    assert_eq!(empty, 0);
}

#[tokio::test]
async fn a_turn_mode_granted_guards_in_hook_call_is_still_guarded() {
    let fake = answer(answer(base(), "gb", None), "ga", None);
    let w = world(&[GuardDef { uses: json!({"capabilities": ["echo"]}), ..gd("gb", json!({}), true) }, GuardDef { uses: json!({"llm": true}), ..gd("ga", json!({"scope": "all"}), false) }], fake, true).await;
    common::seed_service_principal(&w.pool, "ga").await;
    let (_, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    let gb_token = w.fake.calls_with_delegation().into_iter().find(|((e, _, t), _)| e == &ep("gb") && t == CALL).and_then(|(_, d)| d).expect("gb got a delegation");
    let (a0, b0) = (guard_dials(&w, "ga"), guard_dials(&w, "gb"));
    let (_, v) = call(&w, &gb_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!((guard_dials(&w, "ga") - a0, guard_dials(&w, "gb") - b0), (1, 0), "the other guard judged gb's in-hook call; gb did not judge itself");
    assert_eq!(hook_delegation(&w, "ga").guard_hops, Some(2));
}

#[tokio::test]
async fn the_skip_is_an_exact_name_match_not_a_prefix_and_the_callers_own_guard_does_not_guard_its_own_call() {
    // `summarise` (the caller) declares the hook and would deny; `summarise_x` shares its prefix and passes
    let fake = answer(answer(base(), "summarise", deny()), "summarise_x", None);
    let w = world(&[gd("summarise", json!({"scope": "all"}), false), gd("summarise_x", json!({"scope": "all"}), false)], fake, true).await;
    let (_, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!(guard_dials(&w, "summarise"), 0, "a guard never guards its own calls");
    assert_eq!(guard_dials(&w, "summarise_x"), 1, "a name that merely starts with the caller's is still a guard");
    assert_eq!(callee_dials(&w), 1);
}

#[tokio::test]
async fn a_callee_that_is_itself_a_guard_is_guarded_by_its_own_hook() {
    let w = world(&[gd("echo", json!({"scope": "all"}), false)], answer(base(), "echo", deny()), true).await;
    let (_, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(v["result"]["content"][0]["text"], "tool call refused by echo");
    assert_eq!(guard_dials(&w, "echo"), 1);
    assert_eq!(callee_dials(&w), 0, "refused before the tool was dialled");
}

#[tokio::test]
async fn a_granted_guard_is_skipped_for_a_user_without_the_grant_on_mcp_and_an_all_guard_is_not() {
    let fake = answer(answer(base(), "gb", deny()), "ga", None);
    let w = world(&[gd("gb", json!({}), false), gd("ga", json!({"scope": "all"}), false)], fake, true).await;
    let (_, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!((guard_dials(&w, "gb"), guard_dials(&w, "ga"), callee_dials(&w)), (0, 1, 1));
    let denies: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'capability:gb' AND verdict = 'deny'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(denies, 1, "the granted-scope guard was authorized (and denied) once for this call; the all guard asked nothing");
    let none: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'capability:ga'").fetch_one(&w.pool).await.unwrap();
    assert_eq!(none, 0);
    // positive control: grant the user the guard and the same call is refused by it
    common::grant_both(&w.pool, &PrincipalId(w.user), CHAN, "capability:gb").await;
    let (_, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(v["result"]["content"][0]["text"], "tool call refused by gb");
    assert_eq!((guard_dials(&w, "gb"), callee_dials(&w)), (1, 1), "the second call was refused before the callee");
}

#[tokio::test]
async fn guards_get_a_child_user_delegation_when_granted_and_a_service_delegation_when_all() {
    let uses = json!({"llm": true});
    let fake = answer(answer(base(), "gb", None), "ga", None);
    let w = world(
        &[
            GuardDef { uses: uses.clone(), ..gd("gb", json!({}), true) },
            GuardDef { uses: uses.clone(), ..gd("ga", json!({"scope": "all"}), false) },
        ],
        fake,
        true,
    )
    .await;
    let ga_svc = common::seed_service_principal(&w.pool, "ga").await;
    let (_, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    let delegation = |g: &str| {
        let d = w
            .fake
            .calls_with_delegation()
            .into_iter()
            .find(|((e, _, t), _)| e == &ep(g) && t == CALL)
            .and_then(|(_, d)| d)
            .unwrap_or_else(|| panic!("{g} got no delegation"));
        w.ring.verify_delegation(&d).unwrap()
    };
    let b = delegation("gb");
    assert_eq!((b.mode, b.sub.as_str(), b.via.as_str(), b.depth), (DelegationMode::Turn, w.user.to_string().as_str(), "capability:gb", 2), "a child of the caller's delegation: same user, depth + 1");
    assert_eq!((b.turn_id.as_deref(), b.channel_instance.as_deref()), (Some("t1"), Some(CHAN)));
    let a = delegation("ga");
    assert_eq!((a.mode, a.sub.as_str(), a.via.as_str(), a.depth, a.epoch), (DelegationMode::Service, ga_svc.0.to_string().as_str(), "capability:ga", 1, Some(0)));
    assert_ne!(a.sub, w.user.to_string(), "an all guard never acts as the user");
    // a missing service principal fails the all row per its on_error (closed: refused, never dialled)
    let w2 = world(&[GuardDef { uses, ..gd("ga", json!({"scope": "all"}), false) }], answer(base(), "ga", None), true).await;
    let (_, v) = call(&w2, &w2.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(v["result"]["content"][0]["text"], "tool call refused: guard ga unavailable");
    assert_eq!((guard_dials(&w2, "ga"), callee_dials(&w2)), (0, 0));
}

/// A turn-mode delegation carrying `guard_hops`, the shape a guard's own hook call arrives with.
fn hops_token(w: &W, hops: Option<u8>, via: &str) -> String {
    let mut c = claims(w.user, DelegationMode::Turn);
    c.via = via.into();
    c.guard_hops = hops;
    w.mint(&c)
}

/// The delegation `who` received for its `on_tool_call` call, verified.
fn hook_delegation(w: &W, who: &str) -> DelegationClaims {
    let d = w
        .fake
        .calls_with_delegation()
        .into_iter()
        .rev()
        .find(|((e, _, t), _)| e == &ep(who) && t == CALL)
        .and_then(|(_, d)| d)
        .unwrap_or_else(|| panic!("{who} got no delegation"));
    w.ring.verify_delegation(&d).unwrap()
}

#[tokio::test]
async fn hook_delegations_carry_judged_hops_plus_one() {
    let uses = json!({"llm": true});
    let fake = answer(answer(base(), "gb", None), "ga", None);
    let w = world(
        &[
            GuardDef { uses: uses.clone(), ..gd("gb", json!({}), true) },
            GuardDef { uses: uses.clone(), ..gd("ga", json!({"scope": "all"}), false) },
        ],
        fake,
        true,
    )
    .await;
    common::seed_service_principal(&w.pool, "ga").await;
    // The judged call holds no hops: both guards' delegations carry 1.
    let (_, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!((hook_delegation(&w, "ga").guard_hops, hook_delegation(&w, "gb").guard_hops), (Some(1), Some(1)), "all and granted");
    // The judged call is itself hop 1: both get 2.
    let (_, v) = call(&w, &hops_token(&w, Some(1), "capability:summarise"), "echo__echo", json!({"text": "x"})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!((hook_delegation(&w, "ga").guard_hops, hook_delegation(&w, "gb").guard_hops), (Some(2), Some(2)), "all and granted");
}

#[tokio::test]
async fn mint_child_copies_guard_hops() {
    let w = world(&[], base(), true).await;
    sqlx::query("UPDATE capability_manifest SET uses = $1 WHERE name = 'echo'").bind(json!({"llm": true})).execute(&w.pool).await.unwrap();
    let hops = |w: &W| -> Vec<Option<u8>> {
        w.fake
            .delegations()
            .into_iter()
            .flatten()
            .map(|t| w.ring.verify_delegation(&t).unwrap())
            .filter(|c| c.via == "capability:echo")
            .map(|c| c.guard_hops)
            .collect()
    };
    let (_, v) = call(&w, &hops_token(&w, Some(2), "capability:summarise"), "echo__echo", json!({})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!(hops(&w), vec![Some(2)], "the child carries the parent's hops");
    // Twin: a parent without the claim yields a child without it.
    let (_, v) = call(&w, &hops_token(&w, None, "capability:summarise"), "echo__echo", json!({})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!(hops(&w), vec![Some(2), None]);
}

#[tokio::test]
async fn a_refused_mcp_call_is_never_shown_to_a_guard() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", None), false).await;
    let refused = |status: u16, v: &Value| status != 200 || v["result"]["isError"] != json!(false);
    // (a) the user holds no `capability:echo`: the gateway refuses at authorization
    let (s, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert!(refused(s, &v), "{s} {v}");
    assert_eq!(guard_dials(&w, "ga"), 0, "an unauthorized call is not shown to a guard");
    // (b) granted, but the tool is approval-gated: refused after the charge (N1 step 10) and BEFORE any guard (N1 amended 2026-12-07).
    common::grant_both(&w.pool, &PrincipalId(w.user), CHAN, "capability:echo").await;
    sqlx::query(r#"UPDATE capability_manifest SET approval_tools = '["echo"]'::jsonb WHERE name = 'echo'"#).execute(&w.pool).await.unwrap();
    let (s, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert!(refused(s, &v), "{s} {v}");
    assert_eq!((guard_dials(&w, "ga"), callee_dials(&w)), (0, 0));
    // (c) positive control: ungated and authorized, the call reaches the guard and the callee
    sqlx::query(r#"UPDATE capability_manifest SET approval_tools = '[]'::jsonb WHERE name = 'echo'"#).execute(&w.pool).await.unwrap();
    let (s, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert!(!refused(s, &v), "{s} {v}");
    assert_eq!((guard_dials(&w, "ga"), callee_dials(&w)), (1, 1));
}

async fn tool_invocation_tokens(w: &W) -> f64 {
    sqlx::query_scalar("SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'tool_invocation'")
        .bind(w.user)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}
async fn give_quota(w: &W) {
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'tool_invocation', 5, 5, 0)")
        .bind(w.user)
        .execute(&w.pool)
        .await
        .unwrap();
}
/// A callee whose `echo` requires a string `text`.
fn strict_callee() -> FakeCapability {
    FakeCapability::new(
        vec![McpTool {
            name: "echo".into(),
            description: "d".into(),
            input_schema: json!({"type": "object", "required": ["text"], "properties": {"text": {"type": "string"}}}), title: None, output_schema: None, annotations: None,
        }],
        HashMap::from([("echo".to_string(), text("echoed"))]),
    )
}
async fn audit_reason_rows(w: &W, reason: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny' AND resource = 'capability:echo' AND reason = $2")
        .bind(w.user)
        .bind(reason)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

/// N1 step 11: a rewrite is checked against the schema again; by then the quota (step 10) is spent and the guard has seen the call.
#[tokio::test]
async fn mcp_guard_rewrite_to_invalid_arguments_is_refused_after_quota() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(strict_callee(), "ga", rewrite(json!({"text": 5}))), true).await;
    give_quota(&w).await;
    let before = tool_invocation_tokens(&w).await;
    let (status, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(is_error(&v), "{v}");
    let text = v["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("arguments for tool echo__echo do not match its input schema: "), "{text}");
    assert_eq!((guard_dials(&w, "ga"), callee_dials(&w)), (1, 0), "the guard saw the call; the callee was never dialled");
    assert!(tool_invocation_tokens(&w).await < before, "the quota was already spent");
    assert_eq!(audit_reason_rows(&w, "invalid_arguments").await, 1, "audited invalid_arguments");
}

/// N1 step 10 then the static gate (amended 2026-12-07): refused after the charge, before any guard (still `approval_required`, audited
/// `workload_call`).
#[tokio::test]
async fn mcp_gated_tool_is_refused_without_any_guard_being_called() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", None), true).await;
    give_quota(&w).await;
    sqlx::query(r#"UPDATE capability_manifest SET approval_tools = '["echo"]'::jsonb WHERE name = 'echo'"#).execute(&w.pool).await.unwrap();
    let before = tool_invocation_tokens(&w).await;
    let (status, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(status, 403, "{v}");
    assert_eq!(v["error"]["message"], "approval_required: this tool requires user approval and cannot be called by a workload");
    assert_eq!((guard_dials(&w, "ga"), callee_dials(&w)), (0, 0), "no guard was called and the callee was never dialled");
    assert!(tool_invocation_tokens(&w).await < before, "the quota is consumed");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND resource = 'approval:echo__echo' AND reason = 'workload_call'")
        .bind(w.user)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn an_mcp_call_under_a_task_delegation_is_guarded_and_audited_with_the_task_id() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    // task_world: alice on chan-1, capability `echo` declaring `uses`, svc:echo, conversation c1
    let t = common::task_world(&pool, json!({"capabilities": ["other"]}), true).await;
    common::seed_capability(&pool, "other", &ep("other"), &[]).await;
    common::grant_both(&pool, &t.principal, "chan-1", "capability:other").await;
    common::seed_capability(&pool, "ga", &ep("ga"), &[CALL]).await;
    sqlx::query(r#"UPDATE capability_manifest SET hook_config = '{"kubeclaw.on_tool_call": {"scope": "all"}}'::jsonb WHERE name = 'ga'"#)
        .execute(&pool)
        .await
        .unwrap();
    let task = common::running_task(&pool, t.principal, "c1", "ext-1").await;
    let fake = Arc::new(
        FakeCapability::new(
            vec![McpTool { name: "ping".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }],
            HashMap::from([("ping".to_string(), text("pong"))]),
        )
        .with_endpoint_answer(&ep("ga"), CALL, CallResult { content: json!([]), is_error: false, structured_content: None }, deny()),
    );
    let ring = KeyRing::generate("k1");
    let (addr, _live, _rules) = start_gateway(&pool, fake.clone(), &ring, ActivityHub::new(ActivityConfig::default()), None).await;
    let token = ring
        .mint_delegation(
            &DelegationClaims { tree: None, cid: None,
                agent_run: None,
                guard_hops: None,
                sub: t.principal.0.to_string(),
                via: "capability:echo".into(),
                mode: DelegationMode::Task,
                turn_id: None,
                channel_instance: Some("chan-1".into()),
                conversation_ref: Some("c1".into()),
                depth: 1,
                epoch: Some(0),
                task_id: Some(task.id.0.to_string()),
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(120),
        )
        .unwrap();
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("x-kubeclaw-delegation", &token)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "other__ping", "arguments": {}}}))
        .send()
        .await
        .unwrap();
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["result"]["content"][0]["text"], "tool call refused by ga", "{v}");
    assert!(fake.calls().iter().all(|(_, _, tool)| tool != "ping"), "the callee was never dialled");
    let rows: Vec<(String, String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT resource, reason, turn_id, via FROM authz_audit WHERE resource LIKE 'guard:%' ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![("guard:ga".to_string(), "call_denied".to_string(), Some(format!("task:{}", task.id.0)), Some("gateway:capability:echo".to_string()))]
    );
}

/// C8 fix round 1: a task-mode call from a capability that declares `on_tool_call` must carry `guard_hops` (a task delegation fetched with
/// the guard's own service token has none); a hook-derived one (hops copied) passes, and a capability without the hook is unaffected.
#[tokio::test]
async fn a_task_mode_call_from_a_guard_capability_needs_guard_hops() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = common::task_world(&pool, json!({"capabilities": ["other"]}), true).await;
    common::seed_capability(&pool, "other", &ep("other"), &[]).await;
    common::grant_both(&pool, &t.principal, "chan-1", "capability:other").await;
    let task = common::running_task(&pool, t.principal, "c1", "ext-1").await;
    let fake = Arc::new(FakeCapability::new(
        vec![McpTool { name: "ping".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }],
        HashMap::from([("ping".to_string(), text("pong"))]),
    ));
    let ring = KeyRing::generate("k1");
    let (addr, _live, _rules) = start_gateway(&pool, fake.clone(), &ring, ActivityHub::new(ActivityConfig::default()), None).await;
    let token = |hops: Option<u8>| {
        let c = DelegationClaims { tree: None, cid: None,
            agent_run: None,
            guard_hops: hops,
            sub: t.principal.0.to_string(),
            via: "capability:echo".into(),
            mode: DelegationMode::Task,
            turn_id: None,
            channel_instance: Some("chan-1".into()),
            conversation_ref: Some("c1".into()),
            depth: 1,
            epoch: Some(0),
            task_id: Some(task.id.0.to_string()),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        };
        ring.mint_delegation(&c, Duration::from_secs(120)).unwrap()
    };
    let go = |tok: String| async move {
        let r = reqwest::Client::new()
            .post(format!("http://{addr}/mcp"))
            .header("x-kubeclaw-delegation", tok)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "other__ping", "arguments": {}}}))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json::<Value>().await.unwrap_or(Value::Null))
    };
    // control: echo declares no hook, so a hop-less task call is unaffected
    let (st, v) = go(token(None)).await;
    assert_eq!((st, is_error(&v)), (200, false), "{v}");
    sqlx::query("UPDATE capability_manifest SET hooks = ARRAY['kubeclaw.on_tool_call'] WHERE name = 'echo'").execute(&pool).await.unwrap();
    let (st, v) = go(token(None)).await;
    assert_eq!(st, 403, "{v}");
    assert!(v["error"]["message"].as_str().unwrap().starts_with("guard_hops_required: "), "{v}");
    // regression (fix round 2): a job-derived chain (a child of a tool Job's task delegation, depth 2) carries no hops and passes
    let c = DelegationClaims { tree: None, cid: None, agent_run: None, guard_hops: None, sub: t.principal.0.to_string(), via: "capability:echo".into(), mode: DelegationMode::Task, turn_id: None, channel_instance: Some("chan-1".into()), conversation_ref: Some("c1".into()), depth: 2, epoch: Some(0), task_id: Some(task.id.0.to_string()), scope: kubeclaw_broker::ScopeClaim::Unscoped };
    let (st, v) = go(ring.mint_delegation(&c, Duration::from_secs(120)).unwrap()).await;
    assert_eq!((st, is_error(&v)), (200, false), "a depth-2 task delegation (hand-built; the job chain is not reachable from this fixture) passes the gate: {v}");
    let (st, v) = go(token(Some(1))).await;
    assert_eq!((st, is_error(&v)), (200, false), "a hook-derived task delegation passes: {v}");
}

const ASK_REFUSAL: &str = "tool call refused: guard ga requires user approval, which a workload cannot give";

#[tokio::test]
async fn an_mcp_ask_is_refused_with_the_workload_text_and_never_dialled() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", ask()), true).await;
    let (status, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(is_error(&v), "{v}");
    assert_eq!(v["result"]["content"][0]["text"], ASK_REFUSAL);
    assert_eq!((guard_dials(&w, "ga"), callee_dials(&w)), (1, 0), "the guard was asked; the callee was never dialled");
}

#[tokio::test]
async fn an_mcp_ask_writes_call_asked_and_workload_call() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", ask()), true).await;
    let _ = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(guard_rows(&w).await, vec![row("guard:ga", "allow", "call_asked", "t1", "gateway:capability:summarise")]);
    let rows: Vec<(String, String, String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT resource, verdict, reason, turn_id, via FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(rows, vec![row("approval:echo__echo", "deny", "workload_call", "t1", "capability:summarise")]);
    // D15: a gateway call has no model, so NO audit row of the call (authorization or approval) carries a rationale.
    let with_rationale: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE rationale IS NOT NULL")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(with_rationale, 0);
}

#[tokio::test]
async fn an_mcp_ask_under_a_task_delegation_is_refused_and_audited_with_the_task_id() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = common::task_world(&pool, json!({"capabilities": ["other"]}), true).await;
    common::seed_capability(&pool, "other", &ep("other"), &[]).await;
    common::grant_both(&pool, &t.principal, "chan-1", "capability:other").await;
    common::seed_capability(&pool, "ga", &ep("ga"), &[CALL]).await;
    sqlx::query(r#"UPDATE capability_manifest SET hook_config = '{"kubeclaw.on_tool_call": {"scope": "all"}}'::jsonb WHERE name = 'ga'"#)
        .execute(&pool)
        .await
        .unwrap();
    let task = common::running_task(&pool, t.principal, "c1", "ext-1").await;
    let fake = Arc::new(
        FakeCapability::new(
            vec![McpTool { name: "ping".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }],
            HashMap::from([("ping".to_string(), text("pong"))]),
        )
        .with_endpoint_answer(&ep("ga"), CALL, CallResult { content: json!([]), is_error: false, structured_content: None }, ask()),
    );
    let ring = KeyRing::generate("k1");
    let (addr, _live, _rules) = start_gateway(&pool, fake.clone(), &ring, ActivityHub::new(ActivityConfig::default()), None).await;
    let token = ring
        .mint_delegation(
            &DelegationClaims { tree: None, cid: None,
                agent_run: None,
                guard_hops: None,
                sub: t.principal.0.to_string(),
                via: "capability:echo".into(),
                mode: DelegationMode::Task,
                turn_id: None,
                channel_instance: Some("chan-1".into()),
                conversation_ref: Some("c1".into()),
                depth: 1,
                epoch: Some(0),
                task_id: Some(task.id.0.to_string()),
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(120),
        )
        .unwrap();
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("x-kubeclaw-delegation", &token)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "other__ping", "arguments": {}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["result"]["isError"], json!(true), "{v}");
    assert_eq!(v["result"]["content"][0]["text"], ASK_REFUSAL, "{v}");
    assert!(fake.calls().iter().all(|(_, _, tool)| tool != "ping"), "the callee was never dialled");
    let rows: Vec<(String, String, String, Option<String>)> =
        sqlx::query_as("SELECT resource, reason, verdict, turn_id FROM authz_audit WHERE resource LIKE 'guard:%' OR resource LIKE 'approval:%' ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let id = Some(format!("task:{}", task.id.0));
    assert_eq!(
        rows,
        vec![
            ("guard:ga".to_string(), "call_asked".to_string(), "allow".to_string(), id.clone()),
            ("approval:other__ping".to_string(), "workload_call".to_string(), "deny".to_string(), id),
        ]
    );
}

/// N1 step 11: a task that ended while a guard ran is not dialled (the 5 s poll only starts with the dial).
#[tokio::test]
async fn an_mcp_call_for_a_task_that_ended_during_the_guards_is_not_dialled() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = common::task_world(&pool, json!({"capabilities": ["other"]}), true).await;
    common::seed_capability(&pool, "other", &ep("other"), &[]).await;
    common::grant_both(&pool, &t.principal, "chan-1", "capability:other").await;
    common::seed_capability(&pool, "ga", &ep("ga"), &[CALL]).await;
    sqlx::query(r#"UPDATE capability_manifest SET hook_config = '{"kubeclaw.on_tool_call": {"scope": "all"}}'::jsonb WHERE name = 'ga'"#)
        .execute(&pool)
        .await
        .unwrap();
    let task = common::running_task(&pool, t.principal, "c1", "ext-1").await;
    let fake = Arc::new(
        FakeCapability::new(
            vec![McpTool { name: "ping".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }],
            HashMap::from([("ping".to_string(), text("pong"))]),
        )
        .with_endpoint_answer(&ep("ga"), CALL, CallResult { content: json!([]), is_error: false, structured_content: None }, None)
        .with_delay(&ep("ga"), Duration::from_millis(600)),
    );
    let ring = KeyRing::generate("k1");
    let (addr, _live, _rules) = start_gateway(&pool, fake.clone(), &ring, ActivityHub::new(ActivityConfig::default()), None).await;
    let token = ring
        .mint_delegation(
            &DelegationClaims { tree: None, cid: None,
                agent_run: None,
                guard_hops: None,
                sub: t.principal.0.to_string(),
                via: "capability:echo".into(),
                mode: DelegationMode::Task,
                turn_id: None,
                channel_instance: Some("chan-1".into()),
                conversation_ref: Some("c1".into()),
                depth: 1,
                epoch: Some(0),
                task_id: Some(task.id.0.to_string()),
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(120),
        )
        .unwrap();
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        kubeclaw_store::task::admin_cancel_task(&pool, task.id, t.principal).await.unwrap();
    };
    let request = reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("x-kubeclaw-delegation", &token)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "other__ping", "arguments": {}}}))
        .send();
    let (_, resp) = tokio::join!(cancel, request);
    let v: Value = resp.unwrap().json().await.unwrap();
    assert_eq!(v["result"]["content"][0]["text"], "capability call cancelled: the turn ended", "{v}");
    assert!(fake.calls().iter().all(|(_, _, tool)| tool != "ping"), "a task that already ended is never dialled");
}

/// The static gate under a task delegation audits under `task:<id>`, as the guard path does.
#[tokio::test]
async fn an_mcp_gated_tool_under_a_task_delegation_is_audited_with_the_task_id() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = common::task_world(&pool, json!({"capabilities": ["other"]}), true).await;
    common::seed_capability(&pool, "other", &ep("other"), &[]).await;
    common::grant_both(&pool, &t.principal, "chan-1", "capability:other").await;
    sqlx::query(r#"UPDATE capability_manifest SET approval_tools = '["ping"]'::jsonb WHERE name = 'other'"#).execute(&pool).await.unwrap();
    let task = common::running_task(&pool, t.principal, "c1", "ext-1").await;
    let fake = Arc::new(FakeCapability::new(
        vec![McpTool { name: "ping".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }],
        HashMap::from([("ping".to_string(), text("pong"))]),
    ));
    let ring = KeyRing::generate("k1");
    let (addr, _live, _rules) = start_gateway(&pool, fake.clone(), &ring, ActivityHub::new(ActivityConfig::default()), None).await;
    let token = ring
        .mint_delegation(
            &DelegationClaims { tree: None, cid: None,
                agent_run: None,
                guard_hops: None,
                sub: t.principal.0.to_string(),
                via: "capability:echo".into(),
                mode: DelegationMode::Task,
                turn_id: None,
                channel_instance: Some("chan-1".into()),
                conversation_ref: Some("c1".into()),
                depth: 1,
                epoch: Some(0),
                task_id: Some(task.id.0.to_string()),
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(120),
        )
        .unwrap();
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("x-kubeclaw-delegation", &token)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "other__ping", "arguments": {}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 403);
    let rows: Vec<(String, String, String, Option<String>)> =
        sqlx::query_as("SELECT resource, reason, verdict, turn_id FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![("approval:other__ping".to_string(), "workload_call".to_string(), "deny".to_string(), Some(format!("task:{}", task.id.0)))]
    );
}

// ---- Subagents D3: run lineage on gateway audit rows -------------------------------------------------------------------------

const RUN_ID: &str = "55555555-5555-5555-5555-555555555555";
fn run_token(w: &W, run: Option<&str>, via: &str) -> String {
    let mut c = claims(w.user, DelegationMode::Turn);
    c.agent_run = run.map(str::to_string);
    c.via = via.into();
    w.mint(&c)
}
/// The run row `RUN_ID` names, owned by the calling user with `echo__echo` among its tools: C3 reads the row of every nested call made
/// under a run token, so a token that carries a run claim needs a real run behind it.
async fn insert_run(w: &W) {
    use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
    let conv: Uuid = sqlx::query_scalar("INSERT INTO conversation (channel_instance_id, conversation_ref, owner_principal) VALUES ($1, 'run-conv', $2) RETURNING id")
        .bind(CHAN)
        .bind(w.user)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    agent_run::insert(
        &w.pool,
        &NewRun {
            id: Some(RUN_ID.parse().unwrap()),
            profile: "general".into(),
            mode: "foreground".into(),
            principal: w.user,
            conversation_id: conv,
            channel_instance_id: CHAN.into(),
            conversation_ref: "run-conv".into(),
            parent_turn_id: "t1".into(),
            parent_tool_use_id: "tu1".into(),
            task_id: None,
            status: RunStatus::Running,
            profile_snapshot: json!({"name": "general"}),
            effective_tools: json!(["echo__echo"]),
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
        Duration::from_secs(60), None,
    )
    .await
    .unwrap();
}
/// (resource, verdict, reason, agent_run_id) of every audit row of the calling user, excluding setup rows.
async fn lineage_rows(w: &W) -> Vec<(String, String, String, Option<Uuid>)> {
    sqlx::query_as("SELECT resource, verdict, reason, agent_run_id FROM authz_audit ORDER BY id")
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn nested_mcp_call_under_a_run_audits_its_id() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", deny()), true).await;
    insert_run(&w).await;
    let run: Uuid = RUN_ID.parse().unwrap();
    let token = run_token(&w, Some(RUN_ID), "capability:summarise");
    let (_, v) = call(&w, &token, "echo__echo", json!({"text": "x"})).await;
    assert!(is_error(&v), "{v}");
    let rows = lineage_rows(&w).await;
    let authz = rows.iter().find(|r| r.0 == "capability:echo").expect("the admission authorize row");
    assert_eq!((authz.1.as_str(), authz.3), ("allow", Some(run)), "admission authorize carries the run: {rows:?}");
    let guard = rows.iter().find(|r| r.0 == "guard:ga").expect("the guard deny row");
    assert_eq!(guard.3, Some(run), "the /mcp guard row carries the run: {rows:?}");
}

#[tokio::test]
async fn gateway_refusals_under_a_run_carry_its_id() {
    let w = world(&[], base(), true).await;
    let run: Uuid = RUN_ID.parse().unwrap();
    // refuse(): an unregistered `via`, and a registered capability the caller does not declare.
    let ghost = run_token(&w, Some(RUN_ID), "capability:ghost");
    let _ = call(&w, &ghost, "echo__echo", json!({})).await;
    let undeclared = run_token(&w, Some(RUN_ID), "capability:summarise");
    let _ = call(&w, &undeclared, "summarise__x", json!({})).await;
    let rows = lineage_rows(&w).await;
    let denies: Vec<_> = rows.iter().filter(|r| r.1 == "deny").collect();
    assert!(denies.len() >= 2, "positive control: both refusals were audited: {rows:?}");
    assert!(denies.iter().all(|r| r.3 == Some(run)), "{rows:?}");
}

#[tokio::test]
async fn parent_turn_calls_carry_no_run_id() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", deny()), true).await;
    let plain = run_token(&w, None, "capability:summarise");
    let _ = call(&w, &plain, "echo__echo", json!({"text": "x"})).await;
    let ghost = run_token(&w, None, "capability:ghost");
    let _ = call(&w, &ghost, "echo__echo", json!({})).await;
    let rows = lineage_rows(&w).await;
    assert!(rows.iter().any(|r| r.0 == "capability:echo") && rows.iter().any(|r| r.0 == "guard:ga") && rows.iter().any(|r| r.1 == "deny" && r.2 != "call_denied"),
        "positive control: authorize, guard and refusal rows exist: {rows:?}");
    assert!(rows.iter().all(|r| r.3.is_none()), "{rows:?}");
}

/// The run ids on the CHILD delegations the callee `echo` actually received (it declares `uses`, so each call gets one).
fn child_runs(w: &W) -> Vec<Option<String>> {
    let tokens: Vec<String> = w.fake.delegations().into_iter().flatten().collect();
    tokens
        .iter()
        .map(|t| w.ring.verify_delegation(t).unwrap())
        .filter(|c| c.via == "capability:echo")
        .map(|c| c.agent_run)
        .collect()
}

#[tokio::test]
async fn mint_child_copies_the_agent_run_claim() {
    let w = world(&[], base(), true).await;
    insert_run(&w).await;
    sqlx::query("UPDATE capability_manifest SET uses = $1 WHERE name = 'echo'").bind(json!({"llm": true})).execute(&w.pool).await.unwrap();
    let (_, v) = call(&w, &run_token(&w, Some(RUN_ID), "capability:summarise"), "echo__echo", json!({})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!(child_runs(&w), vec![Some(RUN_ID.to_string())], "the child carries the parent's run");
    // Twin: a parent without the claim yields a child without it.
    let (_, v) = call(&w, &run_token(&w, None, "capability:summarise"), "echo__echo", json!({})).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!(child_runs(&w), vec![Some(RUN_ID.to_string()), None]);
}

#[tokio::test]
async fn approval_refusal_audit_under_a_run_carries_its_id() {
    let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", ask()), true).await;
    insert_run(&w).await;
    let run: Uuid = RUN_ID.parse().unwrap();
    let _ = call(&w, &run_token(&w, Some(RUN_ID), "capability:summarise"), "echo__echo", json!({})).await;
    let _ = call(&w, &run_token(&w, None, "capability:summarise"), "echo__echo", json!({})).await;
    let rows: Vec<(String, Option<Uuid>)> =
        sqlx::query_as("SELECT reason, agent_run_id FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(rows, vec![("workload_call".to_string(), Some(run)), ("workload_call".to_string(), None)]);
}

// ---- C2 Task 5: activity events for nested calls --------------------------------------------------------------------------

/// The tool events of turn `t1` the hub published while `f` ran, in order (kind, projected detail-level JSON).
async fn tool_events<F: std::future::Future>(w: &W, f: F) -> (F::Output, Vec<(&'static str, Value)>) {
    use kubeclaw_coordinator::activity::access::Level;
    use kubeclaw_coordinator::activity::event::project;
    use kubeclaw_coordinator::activity::PublishedItem;
    let mut rx = w.hub.subscribe();
    let out = f.await;
    let mut seen = vec![];
    while let Ok(p) = rx.try_recv() {
        if let PublishedItem::Event(e) = &p.item {
            if e.turn_id == "t1" && e.body.kind().starts_with("tool.") {
                seen.push((e.body.kind(), project(e, "ep", Level::Detail, true)));
            }
        }
    }
    (out, seen)
}

#[tokio::test]
async fn nested_turn_mode_call_publishes_started_and_finished_with_via() {
    let w = world(&[], base(), true).await;
    give_quota(&w).await;
    let (_, ev) = tool_events(&w, call(&w, &w.turn_token, "echo__echo", json!({"text": "x"}))).await;
    let kinds: Vec<_> = ev.iter().map(|e| e.0).collect();
    assert_eq!(kinds, ["tool.started", "tool.finished"], "{ev:?}");
    let (s, f) = (&ev[0].1, &ev[1].1);
    assert_eq!((s["tool"].as_str(), s["via"].as_str()), (Some("echo__echo"), Some("capability:summarise")), "{s}");
    assert_eq!(s["arguments_json"], json!({"text": "x"}).to_string());
    assert!(s["call_id"].as_str().unwrap().starts_with("gw-") && s["call_index"].is_null(), "{s}");
    assert_eq!((f["call_id"].clone(), f["ok"].clone(), f["via"].as_str(), f["filtered"].as_str()), (s["call_id"].clone(), json!(true), Some("capability:summarise"), Some("none")), "{f}");
    assert!(f["code"].is_null() && f["refused_by"].is_null(), "{f}");
}

#[tokio::test]
async fn nested_refusals_finish_with_their_refused_by() {
    // static gate -> approval; guard deny -> guard; guard ask -> approval
    let w = world(&[], base(), true).await;
    give_quota(&w).await;
    sqlx::query(r#"UPDATE capability_manifest SET approval_tools = '["echo"]'::jsonb WHERE name = 'echo'"#).execute(&w.pool).await.unwrap();
    let (_, ev) = tool_events(&w, call(&w, &w.turn_token, "echo__echo", json!({"text": "x"}))).await;
    assert_eq!(ev.iter().map(|e| e.0).collect::<Vec<_>>(), ["tool.started", "tool.finished"], "{ev:?}");
    assert_eq!((ev[1].1["ok"].clone(), ev[1].1["refused_by"].as_str(), ev[1].1["code"].as_str()), (json!(false), Some("approval"), Some("approval_required")), "{ev:?}");

    for (verdict, by) in [(deny(), "guard"), (ask(), "approval")] {
        let w = world(&[gd("ga", json!({"scope": "all"}), false)], answer(base(), "ga", verdict), true).await;
        give_quota(&w).await;
        let (_, ev) = tool_events(&w, call(&w, &w.turn_token, "echo__echo", json!({"text": "x"}))).await;
        assert_eq!(ev.iter().map(|e| e.0).collect::<Vec<_>>(), ["tool.started", "tool.finished"], "{ev:?}");
        assert_eq!((ev[1].1["ok"].clone(), ev[1].1["refused_by"].as_str()), (json!(false), Some(by)), "{ev:?}");
    }
}

/// A handler future dropped mid-call (a client disconnect) still closes the started row: one finish, with `via`, code `cancelled`.
#[tokio::test]
async fn a_dropped_nested_call_finishes_once_with_via_and_cancelled() {
    // The request is dropped by the caller going away (the deadline now ends a slow dial cleanly, see D5).
    let w = world(&[], base().with_delay(&ep("echo"), Duration::from_secs(30)), true).await;
    give_quota(&w).await;
    let (_, ev) = tool_events(&w, async {
        let _ = tokio::time::timeout(Duration::from_millis(300), call(&w, &w.turn_token, "echo__echo", json!({"text": "x"}))).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    })
    .await;
    assert_eq!(ev.iter().map(|e| e.0).collect::<Vec<_>>(), ["tool.started", "tool.finished"], "{ev:?}");
    let f = &ev[1].1;
    assert_eq!((f["ok"].clone(), f["code"].as_str(), f["via"].as_str(), f["call_id"].clone()), (json!(false), Some("cancelled"), Some("capability:summarise"), ev[0].1["call_id"].clone()), "{f}");
}

#[tokio::test]
async fn service_mode_nested_call_publishes_nothing() {
    let w = world(&[], base(), true).await;
    let (_, ev) = tool_events(&w, call(&w, &w.service_token, "echo__echo", json!({"text": "x"}))).await;
    assert!(ev.is_empty(), "{ev:?}");
}

#[tokio::test]
async fn a_call_refused_before_the_charge_publishes_nothing() {
    let w = world(&[], base(), true).await;
    let (_, ev) = tool_events(&w, call(&w, &w.turn_token, "echo__missing", json!({}))).await;
    assert!(ev.is_empty(), "{ev:?}");
}

/// C6 task 2: `tool.finished.filtered` follows the nested output rules pass (none, redacted, withheld).
#[tokio::test]
async fn activity_filtered_reflects_the_nested_pass() {
    use chrono::Utc;
    use kubeclaw_store::tool_output_rule::{Matcher, ToolOutputRule};
    let cap = FakeCapability::new(
        vec![McpTool { name: "echo".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }],
        HashMap::from([("echo".to_string(), text("a SECRET b"))]),
    );
    let w = world(&[], cap, true).await;
    give_quota(&w).await;
    let rule = |name: &str, action: &str, nested: bool| ToolOutputRule {
        name: name.into(),
        matcher: Matcher { kind: "literal".into(), value: "SECRET".into() },
        action: action.into(),
        tools: vec!["echo__echo".into()],
        label: None,
        rich: "keep".into(),
        enabled: true,
        apply_to_nested: nested,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let mut seen = Vec::new();
    for (rows, want) in [
        (vec![rule("r", "redact", false)], "none"),
        (vec![rule("r", "redact", true)], "redacted"),
        (vec![rule("r", "withhold", true)], "withheld"),
    ] {
        w.rules.install_rows(rows);
        let (_, ev) = tool_events(&w, call(&w, &w.turn_token, "echo__echo", json!({}))).await;
        seen.push((ev[1].1["filtered"].as_str().unwrap_or("?").to_string(), want));
    }
    assert!(seen.iter().all(|(got, want)| got == want), "{seen:?}");
}

// ---- C10 D5: guard time counts inside the /mcp deadline, and a call that runs out of time ends cleanly ----

const NO_TIME_TEXT: &str = "the call had no time left after its guards";
const TIMED_OUT_TEXT: &str = "the capability did not answer in time";

/// The `kubeclaw_gateway_tool_calls_total{capability="echo",outcome}` series, read from the process-wide metrics (0 when absent).
fn echo_outcome(outcome: &str) -> f64 {
    let series = format!(r#"kubeclaw_gateway_tool_calls_total{{capability="echo",outcome="{outcome}"}}"#);
    kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix(series.as_str()).and_then(|r| r.trim().parse::<f64>().ok()))
        .unwrap_or(0.0)
}

fn slow_guard_cfg() -> GuardDef {
    gd("ga", json!({"scope": "all", "budget_secs": 30}), false)
}

/// A guard with a 30 s budget that takes longer than the whole base deadline still lets the call be dialled: the guard's budget stretches
/// the deadline and the refund keeps only the time it used.
#[tokio::test]
async fn a_slow_guard_inside_its_budget_does_not_end_the_call_in_a_504_and_the_call_is_dialled() {
    let cap = answer(base(), "ga", None).with_delay(&ep("ga"), Duration::from_millis(3500));
    let w = world_with_deadline(Some(Duration::from_secs(4)), &[slow_guard_cfg()], cap, true).await;
    give_quota(&w).await;
    let (s, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(s, 200, "{v}");
    assert!(!is_error(&v), "{v}");
    assert_eq!((guard_dials(&w, "ga"), callee_dials(&w)), (1, 1), "the guard ran and the callee was dialled");
}

/// A guard that outlasts the whole deadline is not a 504 (its budget holds the deadline open and the refund keeps the time it used), but
/// the time left once it is done is under the 2 s floor: no dial, a clean isError, the quota stays spent, one audit row.
#[tokio::test]
async fn a_guard_that_leaves_less_than_two_seconds_ends_the_call_deadline_after_the_charge_with_no_dial() {
    let cap = answer(base(), "ga", None).with_delay(&ep("ga"), Duration::from_millis(2000));
    let w = world_with_deadline(Some(Duration::from_millis(1500)), &[slow_guard_cfg()], cap, true).await;
    give_quota(&w).await;
    let before = tool_invocation_tokens(&w).await;
    let series0 = echo_outcome("deadline");
    let (s, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(s, 200, "a clean tool result, not a 504: {v}");
    assert!(is_error(&v), "{v}");
    assert_eq!(v["result"]["content"][0]["text"], NO_TIME_TEXT, "{v}");
    // `>=`: other tests of this binary count outcomes of the same callee concurrently.
    assert!(echo_outcome("deadline") >= series0 + 1.0, "the `deadline` series incremented");
    assert_eq!(guard_dials(&w, "ga"), 1, "the guard ran");
    assert_eq!(callee_dials(&w), 0, "never dialled");
    assert_eq!(tool_invocation_tokens(&w).await, before - 1.0, "the quota unit stays spent");
    assert_eq!(audit_reason_rows(&w, "deadline").await, 1);
}

/// A dial that outlasts the remaining time ends as `timed_out` before the request deadline fires.
#[tokio::test]
async fn a_dial_that_outlasts_the_remaining_time_is_call_timed_out_after_the_charge() {
    let w = world_with_deadline(Some(Duration::from_secs(4)), &[], base().with_delay(&ep("echo"), Duration::from_secs(30)), true).await;
    give_quota(&w).await;
    let before = tool_invocation_tokens(&w).await;
    let series0 = echo_outcome("timed_out");
    let (s, v) = call(&w, &w.turn_token, "echo__echo", json!({"text": "x"})).await;
    assert_eq!(s, 200, "a clean tool result, not a 504: {v}");
    assert!(is_error(&v), "{v}");
    assert_eq!(v["result"]["content"][0]["text"], TIMED_OUT_TEXT, "{v}");
    assert!(echo_outcome("timed_out") >= series0 + 1.0, "the `timed_out` series incremented");
    assert_eq!(tool_invocation_tokens(&w).await, before - 1.0, "the quota unit stays spent");
    assert_eq!(audit_reason_rows(&w, "timed_out").await, 1);
}

// ---- a guard's rewrite is judged by the other guards (nested calls) ----

fn orig() -> Value {
    json!({"text": "x"})
}
fn rewritten() -> Value {
    json!({"text": "y"})
}
/// `zz` rewrites every call it sees to `rewritten()`.
fn zz_rewrites(cap: FakeCapability) -> FakeCapability {
    answer(cap, "zz", rewrite(rewritten()))
}
/// `guard` gives `on_rewritten` for a call whose arguments are `rewritten()` and passes any other.
fn judges_rewrite(cap: FakeCapability, guard: &str, on_rewritten: Responded) -> FakeCapability {
    cap.with_responder(
        &ep(guard),
        CALL,
        Arc::new(move |payload, _| if payload["arguments"] == rewritten() { on_rewritten.clone() } else { Responded::meta(None) }),
    )
}
fn all(name: &'static str) -> GuardDef {
    gd(name, json!({"scope": "all"}), false)
}
const NOTE: &str = "arguments were modified by guard zz";

/// A peer denies a rewrite it would have denied, for a user-mode and a service-mode delegation alike: the refusal is the guard's, the
/// callee is never dialled and the rows run rewritten, digest, denied.
#[tokio::test]
async fn a_peer_denies_a_rewrite_on_mcp() {
    for (service, audit_id) in [(false, "t1"), (true, "service:summarise")] {
        let fake = judges_rewrite(zz_rewrites(base()), "dlp", Responded::meta(deny()));
        let w = world(&[all("dlp"), all("zz")], fake, true).await;
        let token = if service { &w.service_token } else { &w.turn_token };
        let (status, v) = call(&w, token, "echo__echo", orig()).await;
        assert_eq!(status, 200, "{v}");
        assert!(is_error(&v), "{service}: {v}");
        assert_eq!(v["result"]["content"][0]["text"], "tool call refused by dlp", "{service}");
        assert_eq!(callee_dials(&w), 0, "{service}: the callee was never dialled");
        let via = "gateway:capability:summarise";
        assert_eq!(
            guard_rows(&w).await,
            vec![
                row("guard:zz", "allow", "call_rewritten", audit_id, via),
                row("guard:zz", "allow", &digest_reason(&rewritten()), audit_id, via),
                row("guard:dlp", "deny", "call_denied", audit_id, via),
            ],
            "{service}"
        );
        // control: the peer passing the rewrite lets the call through with the rewritten arguments
        let fake = judges_rewrite(zz_rewrites(base()), "dlp", Responded::meta(None));
        let w = world(&[all("dlp"), all("zz")], fake, true).await;
        let token = if service { &w.service_token } else { &w.turn_token };
        let (_, v) = call(&w, token, "echo__echo", orig()).await;
        assert!(!is_error(&v), "{service}: {v}");
        assert_eq!(callee_args(&w), vec![rewritten()], "{service}");
        assert_eq!(v["result"]["content"][0]["text"], NOTE, "{service}");
    }
}

/// The second pass leaves out the rewriter and the calling capability's own guard.
#[tokio::test]
async fn the_calling_capability_and_the_rewriter_are_both_skipped() {
    // `summarise` is the calling capability and declares the hook as well
    let fake = judges_rewrite(zz_rewrites(answer(base(), "summarise", None)), "dlp", Responded::meta(None));
    let w = world(&[all("dlp"), all("summarise"), all("zz")], fake, true).await;
    let (_, v) = call(&w, &w.turn_token, "echo__echo", orig()).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!(
        (guard_dials(&w, "summarise"), guard_dials(&w, "zz"), guard_dials(&w, "dlp")),
        (0, 1, 2),
        "the caller's own guard never, the rewriter once, the peer once per pass"
    );
    let seen_by_dlp = hook_args(&w, "dlp");
    assert_eq!(seen_by_dlp.iter().filter(|a| a["arguments"] == rewritten()).count(), 1, "the second pass carries the rewritten arguments");
    assert_eq!(callee_args(&w), vec![rewritten()]);
}

/// A granted guard that judges both passes is authorized once for the call, not once per pass: one `capability:<guard>` invoke row.
#[tokio::test]
async fn a_granted_guard_gets_one_invoke_audit_row_per_call() {
    let fake = judges_rewrite(zz_rewrites(base()), "gb", Responded::meta(None));
    let w = world(&[gd("gb", json!({}), true), all("zz")], fake, true).await;
    let (_, v) = call(&w, &w.turn_token, "echo__echo", orig()).await;
    assert!(!is_error(&v), "{v}");
    assert_eq!(guard_dials(&w, "gb"), 2, "positive control: the granted guard judged both passes");
    let invokes: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'capability:gb' AND verb = 'invoke'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(invokes, 1, "the second pass reuses the first pass's authorization");
}

/// A second rewrite on the second pass is a refusal: the callee is never dialled and no rewritten arguments run.
#[tokio::test]
async fn a_second_rewrite_on_the_second_pass_is_refused_as_disagreement() {
    let fake = zz_rewrites(base()).with_responder(
        &ep("dlp"),
        CALL,
        Arc::new(|payload, _| if payload["arguments"] == rewritten() { Responded::meta(rewrite(json!({"text": "z"}))) } else { Responded::meta(None) }),
    );
    let w = world(&[all("dlp"), all("zz")], fake, true).await;
    let (status, v) = call(&w, &w.turn_token, "echo__echo", orig()).await;
    assert_eq!(status, 200, "{v}");
    assert!(is_error(&v), "{v}");
    assert_eq!(v["result"]["content"][0]["text"], "tool call refused: guards disagree");
    assert_eq!(callee_dials(&w), 0, "neither rewrite ran");
    assert_eq!(guard_dials(&w, "dlp"), 2, "positive control: the peer judged both passes");
}

/// A closed failure of a peer on the second pass refuses the call, whether the peer answers `isError` or times out.
#[tokio::test]
async fn a_closed_failure_of_a_peer_on_the_second_pass_refuses_the_call() {
    for how in ["isError", "timeout"] {
        let answered = if how == "isError" {
            Responded { result: CallResult { content: json!([]), is_error: true, structured_content: None }, ..Responded::meta(None) }
        } else {
            Responded::failing(kubeclaw_coordinator::capability::ErrorClass::Timeout)
        };
        let fake = judges_rewrite(zz_rewrites(base()), "dlp", answered);
        let w = world(&[all("dlp"), all("zz")], fake, true).await;
        let (status, v) = call(&w, &w.turn_token, "echo__echo", orig()).await;
        assert_eq!(status, 200, "{how}: {v}");
        assert!(is_error(&v), "{how}: {v}");
        assert_eq!(v["result"]["content"][0]["text"], "tool call refused: guard dlp unavailable", "{how}");
        assert_eq!(callee_dials(&w), 0, "{how}");
        assert_eq!(guard_dials(&w, "dlp"), 2, "{how}: the failure was on the second pass");
    }
}

/// A peer's ask on the rewritten arguments is a workload ask: refused, never dialled.
#[tokio::test]
async fn an_ask_on_the_rewritten_arguments_is_refused_for_a_workload() {
    let fake = judges_rewrite(zz_rewrites(base()), "dlp", Responded::meta(ask()));
    let w = world(&[all("dlp"), all("zz")], fake, true).await;
    let (_, v) = call(&w, &w.turn_token, "echo__echo", orig()).await;
    assert!(is_error(&v), "{v}");
    assert_eq!(v["result"]["content"][0]["text"], "tool call refused: guard dlp requires user approval, which a workload cannot give");
    assert_eq!(callee_dials(&w), 0);
    let approvals: Vec<(String, String, String)> =
        sqlx::query_as("SELECT resource, verdict, reason FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(approvals, vec![("approval:echo__echo".to_string(), "deny".to_string(), "workload_call".to_string())]);
    let via = "gateway:capability:summarise";
    assert_eq!(
        guard_rows(&w).await,
        vec![
            row("guard:zz", "allow", "call_rewritten", "t1", via),
            row("guard:zz", "allow", &digest_reason(&rewritten()), "t1", via),
            row("guard:dlp", "allow", "call_asked", "t1", via),
        ]
    );
}

/// A nested output rule that withholds the result of a rewritten call still leaves the note first.
#[tokio::test]
async fn a_withheld_nested_result_keeps_the_note() {
    use chrono::Utc;
    use kubeclaw_store::tool_output_rule::{Matcher, ToolOutputRule};
    let w = world(&[all("zz")], zz_rewrites(base()), true).await;
    w.rules.install_rows(vec![ToolOutputRule {
        name: "r".into(),
        matcher: Matcher { kind: "literal".into(), value: "echoed".into() },
        action: "withhold".into(),
        tools: vec!["echo__echo".into()],
        label: None,
        rich: "keep".into(),
        enabled: true,
        apply_to_nested: true,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }]);
    let (_, v) = call(&w, &w.turn_token, "echo__echo", orig()).await;
    assert_eq!(v["result"]["content"][0]["text"], NOTE, "{v}");
    assert_eq!(v["result"]["content"][1]["text"], kubeclaw_coordinator::output_rules::WITHHELD, "{v}");
    assert_eq!(v["result"]["content"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(callee_dials(&w), 1, "positive control: the call was dialled and its result withheld");
}

/// The stretch of the request deadline covers both passes: each pass takes 3 s of a 4 s budget (the longest of any guard), the request's
/// own deadline is 1 s, and a stretch of one budget (5 s in all) would end the request during the second pass.
#[tokio::test]
async fn the_deadline_stretch_covers_two_passes() {
    let fake = judges_rewrite(zz_rewrites(base()), "dlp", Responded::meta(deny())).with_delay(&ep("dlp"), Duration::from_secs(3));
    let w = world_with_deadline(Some(Duration::from_secs(1)), &[gd("dlp", json!({"scope": "all", "budget_secs": 4}), false), gd("zz", json!({"scope": "all", "budget_secs": 1}), false)], fake, true).await;
    give_quota(&w).await;
    let started = std::time::Instant::now();
    let (status, v) = call(&w, &w.turn_token, "echo__echo", orig()).await;
    assert!(started.elapsed() > Duration::from_millis(5500), "positive control: both passes ran, past one stretch: {:?}", started.elapsed());
    assert_eq!(status, 200, "the peer's refusal is delivered, not a timeout: {v}");
    assert_eq!(v["result"]["content"][0]["text"], "tool call refused by dlp", "{v}");
    assert_eq!(guard_dials(&w, "dlp"), 2, "both passes ran");
    assert_eq!(callee_dials(&w), 0);
}
