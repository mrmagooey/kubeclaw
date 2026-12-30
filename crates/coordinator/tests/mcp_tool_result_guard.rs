//! Nested `/mcp` results under the `on_tool_result` guards (docs/specs/2026-12-29-v2-nested-result-guards.md): the real gateway router
//! and a real Postgres, a `FakeCapability` answering per (endpoint, tool). Capabilities: `summarise` (the caller,
//! `uses.capabilities = ["echo"]`), `echo` (the callee, tool `echo`) and the guards, each at `http://<name>:8080/mcp`. User `u` holds
//! `capability:echo` (grants ∩ channel ceiling) on `chan`; the service principal `svc:summarise` holds it through a role binding. The
//! calls run under a turn delegation of turn `t1` (user mode) unless a test mints a task or a service delegation.
mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::activity::{
    ActivityConfig, ActivityHub, ActivityTurn, EntryInfo, EntryKind,
};
use kubeclaw_coordinator::capability::fake::Responded;
use kubeclaw_coordinator::capability::health::CapabilityHealth;
use kubeclaw_coordinator::capability::ErrorClass;
use kubeclaw_coordinator::fake_sync::Gate;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::output_rules::{OutputRules, WITHHELD};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::{CallResult, FakeCapability, McpTool};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_proto::SchemaKind;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const CALL: &str = "kubeclaw.on_tool_call";
const RESULT: &str = "kubeclaw.on_tool_result";
const CHAN: &str = "chan";
const VIA: &str = "gateway:capability:summarise";
/// What the callee's text, image data, structured content and key carry in the "never reaches the caller" tests.
const MARK: &str = "CALLEEMARK";
const NOTE: &str = "arguments were modified by guard zz";

fn ep(name: &str) -> String {
    format!("http://{name}:8080/mcp")
}
fn text(t: &str) -> CallResult {
    CallResult {
        content: json!([{"type": "text", "text": t}]),
        is_error: false,
        structured_content: None,
    }
}
fn echo_tool() -> McpTool {
    McpTool {
        name: "echo".into(),
        description: "d".into(),
        input_schema: json!({"type": "object"}),
        title: None,
        output_schema: None,
        annotations: None,
    }
}
/// The callee answers `r` to every call of `echo`.
fn callee(r: CallResult) -> FakeCapability {
    FakeCapability::new(vec![echo_tool()], HashMap::from([("echo".to_string(), r)]))
}
/// The callee: tool `echo` answers `echoed`.
fn base() -> FakeCapability {
    callee(text("echoed"))
}
/// The callee answers a text block, an image block and `structuredContent`, each carrying `MARK`.
fn marked() -> CallResult {
    CallResult {
        content: json!([
            {"type": "text", "text": format!("a {MARK} b")},
            {"type": "image", "data": MARK, "mimeType": "image/png"}
        ]),
        is_error: false,
        structured_content: Some(json!({"k": MARK, MARK: 1})),
    }
}
/// `guard` answers its `on_tool_result` with `content`, `is_error` and `meta`.
fn result_answer(
    cap: FakeCapability,
    guard: &str,
    content: Value,
    is_error: bool,
    meta: Option<Value>,
) -> FakeCapability {
    cap.with_endpoint_answer(
        &ep(guard),
        RESULT,
        CallResult {
            content,
            is_error,
            structured_content: None,
        },
        meta,
    )
}
fn passes(cap: FakeCapability, guard: &str) -> FakeCapability {
    result_answer(cap, guard, json!([]), false, None)
}
fn denies(cap: FakeCapability, guard: &str) -> FakeCapability {
    result_answer(
        cap,
        guard,
        json!([]),
        false,
        Some(json!({"kubeclaw/verdict": "deny"})),
    )
}
fn replaces(cap: FakeCapability, guard: &str, with: &str) -> FakeCapability {
    result_answer(
        cap,
        guard,
        json!([{"type": "text", "text": with}]),
        false,
        Some(json!({"kubeclaw/verdict": "replace"})),
    )
}
/// The guard answers `isError` without a verdict: a malfunction.
fn fails(cap: FakeCapability, guard: &str) -> FakeCapability {
    result_answer(cap, guard, json!([]), true, None)
}
/// The guard's hook call fails at the transport.
fn unreachable(cap: FakeCapability, guard: &str) -> FakeCapability {
    cap.with_responder(
        &ep(guard),
        RESULT,
        Arc::new(|_, _| Responded::failing(ErrorClass::ConnectRefused)),
    )
}
/// `zz` rewrites every call it is shown to `{"text": "y"}`.
fn zz_rewrites(cap: FakeCapability) -> FakeCapability {
    cap.with_endpoint_answer(
        &ep("zz"),
        CALL,
        CallResult {
            content: json!([]),
            is_error: false,
            structured_content: None,
        },
        Some(json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": {"text": "y"}})),
    )
}

struct GuardDef {
    name: &'static str,
    /// `kubeclaw.on_tool_result` or `kubeclaw.on_tool_call`; two defs of one name declare both hooks.
    hook: &'static str,
    /// the `hook_config[hook]` entry
    cfg: Value,
    /// does `u` hold `invoke capability:<name>` under the channel ceiling
    granted: bool,
    /// the manifest's `uses` (a guard that is also the caller or the callee keeps that row's)
    uses: Value,
}
/// An `all` result guard with `cfg` merged in.
fn rg(name: &'static str, extra: Value) -> GuardDef {
    let mut cfg = json!({"scope": "all"});
    if let Value::Object(m) = extra {
        cfg.as_object_mut().unwrap().extend(m);
    }
    GuardDef {
        name,
        hook: RESULT,
        cfg,
        granted: false,
        uses: json!({}),
    }
}
/// An `all` call guard.
fn cg(name: &'static str) -> GuardDef {
    GuardDef {
        name,
        hook: CALL,
        cfg: json!({"scope": "all"}),
        granted: false,
        uses: json!({}),
    }
}

struct W {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    live: Arc<LiveTurns>,
    user: Uuid,
    fake: Arc<FakeCapability>,
    hub: Arc<ActivityHub>,
    rules: Arc<OutputRules>,
    /// Keeps the activity entry of turn `t1` open.
    _entry: ActivityTurn,
    turn_token: String,
    /// A service delegation of `svc:summarise` (`via` `capability:summarise`).
    service_token: String,
    _g: kubeclaw_test_support::Guard,
}

#[derive(Default)]
struct Opts {
    deadline: Option<Duration>,
    health: Option<CapabilityHealth>,
    grant_callee: bool,
    /// `KUBECLAW_GATEWAY_SERVICE_GUARDS=off`
    service_guards_off: bool,
    /// the operator ceiling of a declared tool timeout
    tool_max: Option<Duration>,
}

async fn start_gateway_with(
    pool: &PgPool,
    fake: Arc<FakeCapability>,
    ring: &KeyRing,
    hub: Arc<ActivityHub>,
    opts: &Opts,
) -> (std::net::SocketAddr, Arc<LiveTurns>, Arc<OutputRules>) {
    let live = Arc::new(LiveTurns::default());
    let mut state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        live.clone(),
        GatewayConfig::from_lookup(|_| None).unwrap(),
        "http://127.0.0.1:1",
    )
    .unwrap()
    .with_capabilities(fake)
    .with_service_guards(!opts.service_guards_off);
    if let Some(d) = opts.deadline {
        state = state.with_mcp_deadline(d);
    }
    if let Some(h) = &opts.health {
        state = state.with_health(h.clone());
    }
    if let Some(m) = opts.tool_max {
        state = state.with_capability_tool_timeout_max(m);
    }
    state.set_activity(hub);
    let rules = OutputRules::empty();
    state.set_output_rules(rules.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, live, rules)
}

fn turn_claims(sub: Uuid) -> DelegationClaims {
    DelegationClaims {
        tree: None,
        cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: None,
        guard_hops: None,
        sub: sub.to_string(),
        via: "capability:summarise".into(),
        mode: DelegationMode::Turn,
        turn_id: Some("t1".into()),
        channel_instance: Some(CHAN.into()),
        conversation_ref: Some("conv".into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    }
}

fn service_claims(svc: Uuid) -> DelegationClaims {
    DelegationClaims {
        cid: None,
        sub: svc.to_string(),
        mode: DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        epoch: Some(0),
        ..turn_claims(svc)
    }
}

async fn world(guards: &[GuardDef], fake: FakeCapability) -> W {
    world_opts(
        Opts {
            grant_callee: true,
            ..Opts::default()
        },
        guards,
        fake,
    )
    .await
}

async fn world_opts(opts: Opts, guards: &[GuardDef], fake: FakeCapability) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    common::insert_channel(&pool, CHAN).await;
    let user = common::insert_user(&pool, "u").await.0;
    let svc: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind) VALUES ('svc:summarise', 'service') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    common::grant_role(&pool, "user", &svc.to_string(), "invoke", "capability:echo").await;
    for (name, uses) in [
        ("summarise", json!({"capabilities": ["echo"]})),
        ("echo", json!({})),
    ] {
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
        // A second def of the same name adds its hook and its config to the row.
        sqlx::query(
            "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses, hook_config) \
             VALUES ($1, $2, $3, '{}', ARRAY[$4], $6, $5) \
             ON CONFLICT (name) DO UPDATE SET hooks = capability_manifest.hooks || EXCLUDED.hooks, \
             hook_config = capability_manifest.hook_config || EXCLUDED.hook_config",
        )
        .bind(gdef.name)
        .bind(format!("registry.example/{}@sha256:{}", gdef.name, "0".repeat(64)))
        .bind(ep(gdef.name))
        .bind(gdef.hook)
        .bind(json!({ gdef.hook: gdef.cfg }))
        .bind(&gdef.uses)
        .execute(&pool)
        .await
        .unwrap();
        if gdef.granted {
            common::grant_both(
                &pool,
                &PrincipalId(user),
                CHAN,
                &format!("capability:{}", gdef.name),
            )
            .await;
        }
    }
    if opts.grant_callee {
        common::grant_both(&pool, &PrincipalId(user), CHAN, "capability:echo").await;
    }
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
    let (addr, live, rules) =
        start_gateway_with(&pool, fake.clone(), &ring, hub.clone(), &opts).await;
    // the turn is live for the whole test
    std::mem::forget(
        live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4)
            .unwrap(),
    );
    let mut c = turn_claims(user);
    common::bind_call(&live, &mut c);
    let turn_token = ring.mint_delegation(&c, Duration::from_secs(120)).unwrap();
    let service_token = ring
        .mint_delegation(&service_claims(svc), Duration::from_secs(120))
        .unwrap();
    W {
        addr,
        pool,
        ring,
        live,
        user,
        service_token,
        fake,
        hub,
        rules,
        _entry: entry,
        turn_token,
        _g: g,
    }
}

/// One `tools/call` of `echo__echo`: the status and the raw body.
async fn call_raw(addr: std::net::SocketAddr, token: String) -> (u16, String) {
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "echo__echo", "arguments": {"text": "x"}}}))
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.text().await.unwrap())
}

/// One `tools/call` of `echo__echo`: the status and the `result` member.
async fn call(w: &W) -> (u16, Value) {
    let (status, body) = call_raw(w.addr, w.turn_token.clone()).await;
    let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    (status, v["result"].clone())
}

/// How many times the callee's `echo` tool was dialled.
fn callee_dials(w: &W) -> usize {
    w.fake
        .calls()
        .iter()
        .filter(|(e, _, t)| e == &ep("echo") && t == "echo")
        .count()
}
/// How many times `guard` was shown a result.
fn guard_dials(w: &W, guard: &str) -> usize {
    w.fake
        .calls()
        .iter()
        .filter(|(e, _, t)| e == &ep(guard) && t == RESULT)
        .count()
}
/// The `on_tool_result` arguments `guard` received.
fn hook_args(w: &W, guard: &str) -> Vec<Value> {
    // a guard's endpoint only ever receives hook calls in these tests; the result hook's arguments carry `is_error`
    w.fake
        .arguments()
        .into_iter()
        .filter(|(e, a)| e == &ep(guard) && a.get("is_error").is_some())
        .map(|(_, a)| a)
        .collect()
}
type Row = (String, String, String, Option<String>, Option<String>);
/// (resource, verdict, reason, turn_id, via) of every guard audit row.
async fn guard_rows(w: &W) -> Vec<Row> {
    sqlx::query_as("SELECT resource, verdict, reason, turn_id, via FROM authz_audit WHERE resource LIKE 'guard:%' ORDER BY id")
        .fetch_all(&w.pool)
        .await
        .unwrap()
}
fn row(res: &str, verdict: &str, reason: &str) -> Row {
    (
        res.into(),
        verdict.into(),
        reason.into(),
        Some("t1".into()),
        Some(VIA.into()),
    )
}
fn texts(r: &Value) -> Vec<String> {
    r["content"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|b| b["text"].as_str().unwrap_or("<non-text>").to_string())
                .collect()
        })
        .unwrap_or_default()
}
/// The arguments a guard without `include_content` gets for the call of `echo__echo` by `summarise`.
fn meta_args(is_error: bool) -> Value {
    json!({"tool": "echo__echo", "source": "capability", "is_error": is_error, "turn_kind": "gateway", "filtered": false,
           "capability": "echo", "raw_tool": "echo", "calling_capability": "summarise"})
}
fn nested_rule(
    name: &str,
    value: &str,
    action: &str,
) -> kubeclaw_store::tool_output_rule::ToolOutputRule {
    use kubeclaw_store::tool_output_rule::{Matcher, ToolOutputRule};
    ToolOutputRule {
        name: name.into(),
        matcher: Matcher {
            kind: "literal".into(),
            value: value.into(),
        },
        action: action.into(),
        tools: vec!["echo__echo".into()],
        label: None,
        rich: "keep".into(),
        enabled: true,
        apply_to_nested: true,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

#[tokio::test]
async fn a_passing_result_guard_leaves_the_result_unchanged_and_writes_nothing() {
    let w = world(
        &[rg("gr", json!({"include_content": true}))],
        passes(base(), "gr"),
    )
    .await;
    let (status, r) = call(&w).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(
        r,
        json!({"content": [{"type": "text", "text": "echoed"}], "isError": false})
    );
    assert_eq!(
        (guard_dials(&w, "gr"), callee_dials(&w)),
        (1, 1),
        "positive control: the guard WAS shown the result"
    );
    let mut want = meta_args(false);
    want["content"] = json!([{"type": "text", "text": "echoed"}]);
    let sent = hook_args(&w, "gr");
    assert_eq!(sent, vec![want]);
    kubeclaw_proto::validate(SchemaKind::HookOnToolResultArgs, &sent[0])
        .expect("the nested input is pinned to the schema");
    let ctxs = w.fake.contexts();
    let (_, hook_ctx) = ctxs
        .iter()
        .find(|(t, _)| t == RESULT)
        .expect("the guard call");
    assert_eq!(
        (hook_ctx.turn_id.as_deref(), hook_ctx.tool_use_id.as_deref()),
        (Some("t1"), None),
        "no kubeclaw/tool_use_id on /mcp"
    );
    assert!(guard_rows(&w).await.is_empty());
}

#[tokio::test]
async fn a_replace_returns_the_replacement_and_drops_structured_content_and_non_text_blocks() {
    let w = world(
        &[rg("gr", json!({"include_content": true}))],
        replaces(callee(marked()), "gr", "R"),
    )
    .await;
    let (status, r) = call(&w).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(
        r,
        json!({"content": [{"type": "text", "text": "R"}], "isError": false})
    );
    assert!(!r.to_string().contains(MARK), "{r}");
    // the opted-in guard saw what a pass would forward: the content and the structured content
    let sent = hook_args(&w, "gr");
    assert_eq!(sent[0]["structured_content"], json!({"k": MARK, MARK: 1}));
    assert_eq!(sent[0]["content"][1]["type"], "image");
    // control: a passing guard forwards the structured content and the image block as they came
    let w = world(
        &[rg("gr", json!({"include_content": true}))],
        passes(callee(marked()), "gr"),
    )
    .await;
    let (_, r) = call(&w).await;
    assert_eq!(r["structuredContent"], json!({"k": MARK, MARK: 1}), "{r}");
    assert_eq!(r["content"][1]["type"], "image", "{r}");
}

#[tokio::test]
async fn a_replace_keeps_the_original_is_error() {
    let mut failed = text("callee failed");
    failed.is_error = true;
    let w = world(&[rg("gr", json!({}))], replaces(callee(failed), "gr", "R")).await;
    let (_, r) = call(&w).await;
    assert_eq!(
        r,
        json!({"content": [{"type": "text", "text": "R"}], "isError": true})
    );
    let w = world(&[rg("gr", json!({}))], replaces(base(), "gr", "R")).await;
    let (_, r) = call(&w).await;
    assert_eq!(
        r,
        json!({"content": [{"type": "text", "text": "R"}], "isError": false}),
        "control"
    );
}

#[tokio::test]
async fn a_deny_returns_the_fixed_text_and_the_original_never_reaches_the_caller() {
    let w = world(&[rg("gr", json!({}))], denies(callee(marked()), "gr")).await;
    let (status, body) = call_raw(w.addr, w.turn_token.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains(MARK), "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["result"],
        json!({"content": [{"type": "text", "text": "tool result withheld by gr"}], "isError": true})
    );
    assert_eq!(
        guard_rows(&w).await,
        vec![row("guard:gr", "deny", "result_denied")]
    );
}

#[tokio::test]
async fn a_closed_failure_withholds_and_an_open_failure_passes() {
    for open in [false, true] {
        for how in ["isError", "unreachable", "timeout"] {
            let mut cfg = json!({"budget_secs": 1});
            if open {
                cfg["on_error"] = json!("open");
            }
            let fake = match how {
                "isError" => fails(base(), "gr"),
                "unreachable" => unreachable(base(), "gr"),
                _ => passes(base(), "gr").with_delay(&ep("gr"), Duration::from_secs(2)),
            };
            let w = world(&[rg("gr", cfg)], fake).await;
            let (status, r) = call(&w).await;
            let label = format!("{how} open={open}");
            assert_eq!(status, 200, "{label}: {r}");
            assert_eq!(guard_dials(&w, "gr"), 1, "{label}: the guard was asked");
            if open {
                assert_eq!(
                    r,
                    json!({"content": [{"type": "text", "text": "echoed"}], "isError": false}),
                    "{label}"
                );
                assert!(guard_rows(&w).await.is_empty(), "{label}");
            } else {
                assert_eq!(
                    r,
                    json!({"content": [{"type": "text", "text": "tool result withheld: guard gr unavailable"}], "isError": true}),
                    "{label}"
                );
                assert_eq!(
                    guard_rows(&w).await,
                    vec![row("guard:gr", "deny", "result_guard_failed")],
                    "{label}"
                );
            }
        }
    }
}

#[tokio::test]
async fn two_valid_replaces_withhold_as_ambiguous() {
    let fake = replaces(replaces(base(), "ga", "first"), "gb", "second");
    let w = world(&[rg("ga", json!({})), rg("gb", json!({}))], fake).await;
    let (_, r) = call(&w).await;
    assert_eq!(
        r,
        json!({"content": [{"type": "text", "text": "tool result withheld by ga"}], "isError": true})
    );
    assert_eq!(
        guard_rows(&w).await,
        vec![
            row("guard:ga", "deny", "result_ambiguous"),
            row("guard:gb", "deny", "result_ambiguous")
        ]
    );
}

/// For every path but a pass (and an open failure), the answer carries no byte of the callee's result in any member.
#[tokio::test]
async fn a_denied_or_failed_result_never_reaches_the_caller_on_any_path() {
    let big = || {
        callee(CallResult {
            content: json!([{"type": "text", "text": format!("{MARK}{}", "x".repeat(8 * 1024 * 1024))}]),
            is_error: false,
            structured_content: Some(json!({"k": MARK})),
        })
    };
    type Case = (
        &'static str,
        Vec<GuardDef>,
        Box<dyn Fn() -> FakeCapability>,
        Option<&'static str>,
    );
    let cases: Vec<Case> = vec![
        (
            "deny",
            vec![rg("gr", json!({}))],
            Box::new(|| denies(callee(marked()), "gr")),
            Some("tool result withheld by gr"),
        ),
        (
            "closed isError answer",
            vec![rg("gr", json!({}))],
            Box::new(|| fails(callee(marked()), "gr")),
            Some("tool result withheld: guard gr unavailable"),
        ),
        (
            "guard timeout",
            vec![rg("gr", json!({"budget_secs": 1}))],
            Box::new(|| {
                passes(callee(marked()), "gr").with_delay(&ep("gr"), Duration::from_secs(2))
            }),
            Some("tool result withheld: guard gr unavailable"),
        ),
        (
            "payload over the inline ceiling",
            vec![rg("gr", json!({"include_content": true}))],
            Box::new(move || passes(big(), "gr")),
            Some("tool result withheld: guard gr unavailable"),
        ),
        (
            "ambiguous replace",
            vec![rg("ga", json!({})), rg("gb", json!({}))],
            Box::new(|| replaces(replaces(callee(marked()), "ga", "first"), "gb", "second")),
            Some("tool result withheld by ga"),
        ),
        (
            "manifest read error",
            vec![rg("gr", json!({}))],
            Box::new(|| passes(callee(marked()), "gr")),
            None,
        ),
    ];
    for (label, guards, fake, want) in cases {
        let gate = Arc::new(kubeclaw_coordinator::fake_sync::Gate::new());
        let fake = if want.is_none() {
            fake().with_wait_for("echo", gate.clone())
        } else {
            fake()
        };
        let w = world(&guards, fake).await;
        let (status, body) = if want.is_none() {
            // the manifests are read fine by the call phase; the table breaks while the callee works, before the result phase
            let pending = tokio::spawn(call_raw(w.addr, w.turn_token.clone()));
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while callee_dials(&w) == 0 {
                assert!(
                    std::time::Instant::now() < until,
                    "the callee was never dialled"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            sqlx::query("ALTER TABLE capability_manifest RENAME TO capability_manifest_broken")
                .execute(&w.pool)
                .await
                .unwrap();
            gate.open();
            pending.await.unwrap()
        } else {
            call_raw(w.addr, w.turn_token.clone()).await
        };
        assert!(
            !body.contains(MARK),
            "{label}: {}",
            &body[..body.len().min(400)]
        );
        let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        match want {
            Some(t) => {
                assert_eq!(status, 200, "{label}: {v}");
                assert_eq!(
                    v["result"],
                    json!({"content": [{"type": "text", "text": t}], "isError": true}),
                    "{label}"
                );
            }
            None => {
                assert_eq!(status, 500, "{label}: {body}");
                assert!(v.get("result").is_none(), "{label}: no result at all: {v}");
                assert_eq!(callee_dials(&w), 1, "{label}: the callee answered");
            }
        }
    }
}

#[tokio::test]
async fn rules_run_before_guards_and_a_guard_replacement_is_filtered_again() {
    // the guard is shown the redacted text, never the ruled string
    let w = world(
        &[rg("gr", json!({"include_content": true}))],
        replaces(callee(text("a SECRET b")), "gr", "c SECRET d"),
    )
    .await;
    w.rules
        .install_rows(vec![nested_rule("redact-secret", "SECRET", "redact")]);
    let (_, r) = call(&w).await;
    let seen = hook_args(&w, "gr")[0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        !seen.contains("SECRET") && seen.starts_with("a ") && seen.ends_with(" b"),
        "{seen}"
    );
    // the replacement holds the ruled string again: the second pass redacts it
    let t = texts(&r);
    assert_eq!(t.len(), 1, "{r}");
    assert!(
        !t[0].contains("SECRET") && t[0].starts_with("c ") && t[0].ends_with(" d"),
        "{r}"
    );
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(
        r["_meta"],
        json!({"kubeclaw/filtered": true}),
        "the second pass changed the replacement: {r}"
    );
    // a replacement a withhold rule matches becomes the fixed withheld result
    let w = world(&[rg("gr", json!({}))], replaces(base(), "gr", "c BLOCK d")).await;
    w.rules
        .install_rows(vec![nested_rule("withhold-block", "BLOCK", "withhold")]);
    let (_, r) = call(&w).await;
    assert_eq!(
        r,
        json!({"content": [{"type": "text", "text": WITHHELD}], "isError": true, "_meta": {"kubeclaw/filtered": true}})
    );
    // control: without the rule the replacement stands
    let w = world(&[rg("gr", json!({}))], replaces(base(), "gr", "c BLOCK d")).await;
    let (_, r) = call(&w).await;
    assert_eq!(texts(&r), vec!["c BLOCK d".to_string()]);
}

/// The mark describes the text the caller gets; the guard is told only what the first pass did.
#[tokio::test]
async fn the_filtered_flag_describes_the_text_the_caller_gets() {
    type Wrap = fn(FakeCapability, &str) -> FakeCapability;
    let clean: Wrap = |c, g| replaces(c, g, "all clean");
    let dirty: Wrap = |c, g| replaces(c, g, "x SECRET y");
    // (what, rule action or none, callee text, guard, caller is marked, the guard was told)
    type Case = (
        &'static str,
        Option<&'static str>,
        &'static str,
        Wrap,
        bool,
        bool,
    );
    let cases: [Case; 9] = [
        (
            "redact, guard passes",
            Some("redact"),
            "a SECRET b",
            passes,
            true,
            true,
        ),
        (
            "redact, guard replaces with clean text",
            Some("redact"),
            "a SECRET b",
            clean,
            false,
            true,
        ),
        (
            "no hit, guard replaces with text a rule matches",
            Some("redact"),
            "clean",
            dirty,
            true,
            false,
        ),
        (
            "redact, guard denies",
            Some("redact"),
            "a SECRET b",
            denies,
            false,
            true,
        ),
        (
            "withhold, guard passes",
            Some("withhold"),
            "a SECRET b",
            passes,
            true,
            true,
        ),
        (
            "withhold, guard replaces",
            Some("withhold"),
            "a SECRET b",
            clean,
            true,
            true,
        ),
        (
            "withhold, guard denies",
            Some("withhold"),
            "a SECRET b",
            denies,
            true,
            true,
        ),
        (
            "no rule, guard passes",
            None,
            "a SECRET b",
            passes,
            false,
            false,
        ),
        (
            "no hit, guard denies",
            Some("redact"),
            "clean",
            denies,
            false,
            false,
        ),
    ];
    for (why, action, callee_text, guard, marked, told) in cases {
        let w = world(
            &[rg("gr", json!({}))],
            guard(callee(text(callee_text)), "gr"),
        )
        .await;
        if let Some(action) = action {
            w.rules
                .install_rows(vec![nested_rule("r", "SECRET", action)]);
        }
        let (_, r) = call(&w).await;
        let mark = r.get("_meta").cloned();
        let want = marked.then(|| json!({"kubeclaw/filtered": true}));
        assert_eq!(mark, want, "{why}: {r}");
        assert_eq!(hook_args(&w, "gr")[0]["filtered"], json!(told), "{why}");
        assert!(
            !r.to_string().contains("\"r\"")
                && !hook_args(&w, "gr")[0].to_string().contains("SECRET"),
            "{why}: no rule name or text"
        );
    }
}

#[tokio::test]
async fn a_result_the_rules_withheld_stays_withheld_whatever_a_guard_answers() {
    for how in ["pass", "replace", "deny"] {
        let fake = match how {
            "pass" => passes(callee(text("a BLOCK b")), "gr"),
            "replace" => replaces(callee(text("a BLOCK b")), "gr", "clean text"),
            _ => denies(callee(text("a BLOCK b")), "gr"),
        };
        let w = world(&[rg("gr", json!({}))], fake).await;
        w.rules
            .install_rows(vec![nested_rule("r", "BLOCK", "withhold")]);
        let (_, r) = call(&w).await;
        assert_eq!(
            r,
            json!({"content": [{"type": "text", "text": WITHHELD}], "isError": true, "_meta": {"kubeclaw/filtered": true}}),
            "{how}"
        );
        assert_eq!(
            guard_dials(&w, "gr"),
            1,
            "{how}: the guard was shown the withheld form"
        );
    }
}

#[tokio::test]
async fn the_rewrite_note_leads_a_passed_replaced_and_withheld_result() {
    for (how, want) in [
        ("pass", vec![NOTE, "echoed"]),
        ("replace", vec![NOTE, "R"]),
        ("deny", vec![NOTE, "tool result withheld by gr"]),
    ] {
        let fake = match how {
            "pass" => passes(zz_rewrites(base()), "gr"),
            "replace" => replaces(zz_rewrites(base()), "gr", "R"),
            _ => denies(zz_rewrites(base()), "gr"),
        };
        let w = world(
            &[cg("zz"), rg("gr", json!({"include_content": true}))],
            fake,
        )
        .await;
        let (_, r) = call(&w).await;
        assert_eq!(texts(&r), want, "{how}: {r}");
        // the guard saw the note too, as a native result guard does
        assert_eq!(hook_args(&w, "gr")[0]["content"][0]["text"], NOTE, "{how}");
    }
}

#[tokio::test]
async fn a_gateway_made_error_is_not_shown_to_a_guard() {
    let failing_callee = |c: FakeCapability| {
        c.with_responder(
            &ep("echo"),
            "echo",
            Arc::new(|_, _| Responded::failing(ErrorClass::ConnectRefused)),
        )
    };
    // a callee that fails at the transport, three times; the breaker then holds it unreachable
    let health =
        CapabilityHealth::in_memory(kubeclaw_coordinator::capability::health::system_clock());
    let w = world_opts(
        Opts {
            health: Some(health.clone()),
            grant_callee: true,
            ..Opts::default()
        },
        &[rg("gr", json!({}))],
        failing_callee(passes(base(), "gr")),
    )
    .await;
    for _ in 0..3 {
        let (_, r) = call(&w).await;
        assert_eq!(texts(&r), vec!["capability call failed".to_string()], "{r}");
    }
    assert!(health.is_unreachable("echo"), "the breaker opened");
    let (_, r) = call(&w).await;
    assert_eq!(texts(&r), vec!["capability unavailable".to_string()], "{r}");
    assert_eq!(
        guard_dials(&w, "gr"),
        0,
        "a failed or breaker-refused callee is never shown"
    );
    // a dial timeout
    let w = world_opts(
        Opts {
            deadline: Some(Duration::from_secs(4)),
            grant_callee: true,
            ..Opts::default()
        },
        &[rg("gr", json!({}))],
        passes(base(), "gr").with_delay(&ep("echo"), Duration::from_secs(30)),
    )
    .await;
    let (_, r) = call(&w).await;
    assert_eq!(
        texts(&r),
        vec!["the capability did not answer in time".to_string()],
        "{r}"
    );
    assert_eq!(guard_dials(&w, "gr"), 0, "a timed-out dial is never shown");
    // a refused call (the user holds no grant on the callee)
    let w = world_opts(
        Opts::default(),
        &[rg("gr", json!({}))],
        passes(base(), "gr"),
    )
    .await;
    let (status, r) = call(&w).await;
    assert!(status != 200 || r["isError"] == true, "{status} {r}");
    assert_eq!(guard_dials(&w, "gr"), 0, "a refused call is never shown");
    // control: a callee's own isError answer is shown, with is_error true
    let mut failed = text("callee failed");
    failed.is_error = true;
    let w = world(&[rg("gr", json!({}))], passes(callee(failed), "gr")).await;
    let (_, r) = call(&w).await;
    assert_eq!(texts(&r), vec!["callee failed".to_string()], "{r}");
    assert_eq!(hook_args(&w, "gr"), vec![meta_args(true)]);
}

#[tokio::test]
async fn a_refused_call_never_reaches_the_result_guard() {
    let fake = denies(base(), "gr").with_endpoint_answer(
        &ep("gc"),
        CALL,
        CallResult {
            content: json!([]),
            is_error: false,
            structured_content: None,
        },
        Some(json!({"kubeclaw/verdict": "deny"})),
    );
    let w = world(&[cg("gc"), rg("gr", json!({}))], fake).await;
    let (_, r) = call(&w).await;
    assert_eq!(
        texts(&r),
        vec!["tool call refused by gc".to_string()],
        "{r}"
    );
    assert_eq!((callee_dials(&w), guard_dials(&w, "gr")), (0, 0));
    assert_eq!(
        guard_rows(&w).await,
        vec![row("guard:gc", "deny", "call_denied")]
    );
}

/// The `kubeclaw_gateway_tool_calls_total{capability="echo",outcome}` series, read from the process-wide metrics (0 when absent).
fn echo_outcome(outcome: &str) -> f64 {
    let series =
        format!(r#"kubeclaw_gateway_tool_calls_total{{capability="echo",outcome="{outcome}"}}"#);
    kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| {
            l.strip_prefix(series.as_str())
                .and_then(|r| r.trim().parse::<f64>().ok())
        })
        .unwrap_or(0.0)
}

/// The tool events of turn `t1` the hub published while `f` ran, in order (kind, projected detail-level JSON).
async fn tool_events<F: std::future::Future>(
    w: &W,
    f: F,
) -> (F::Output, Vec<(&'static str, Value)>) {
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
async fn a_deny_is_counted_guard_refused_and_published_as_a_guard_refusal() {
    let w = world(&[rg("gr", json!({}))], denies(base(), "gr")).await;
    let before = echo_outcome("guard_refused");
    let ((_, r), ev) = tool_events(&w, call(&w)).await;
    assert_eq!(r["isError"], true, "{r}");
    // `>=`: other tests of this binary refuse calls to the same callee concurrently
    assert!(echo_outcome("guard_refused") - before >= 1.0);
    assert_eq!(
        ev.iter().map(|e| e.0).collect::<Vec<_>>(),
        ["tool.started", "tool.finished"],
        "{ev:?}"
    );
    let f = &ev[1].1;
    assert_eq!(
        (
            f["ok"].clone(),
            f["code"].as_str(),
            f["refused_by"].as_str(),
            f["result_text"].as_str()
        ),
        (
            json!(false),
            Some("guard_refused"),
            Some("guard"),
            Some("tool result withheld by gr")
        ),
        "{f}"
    );
    // control: a pass is an ok finish with the callee's text
    let w = world(&[rg("gr", json!({}))], passes(base(), "gr")).await;
    let (_, ev) = tool_events(&w, call(&w)).await;
    let f = &ev[1].1;
    assert_eq!(
        (
            f["ok"].clone(),
            f["refused_by"].as_str(),
            f["result_text"].as_str()
        ),
        (json!(true), None, Some("echoed")),
        "{f}"
    );
}

#[tokio::test]
async fn deny_replace_and_failure_write_the_native_audit_rows_under_the_gateway_via() {
    for (how, want) in [
        ("deny", row("guard:gr", "deny", "result_denied")),
        ("replace", row("guard:gr", "allow", "result_replaced")),
        ("failure", row("guard:gr", "deny", "result_guard_failed")),
    ] {
        let fake = match how {
            "deny" => denies(base(), "gr"),
            "replace" => replaces(base(), "gr", "R"),
            _ => fails(base(), "gr"),
        };
        let w = world(&[rg("gr", json!({}))], fake).await;
        let _ = call(&w).await;
        assert_eq!(guard_rows(&w).await, vec![want], "{how}");
    }
}

// ------------------------------------------------------------------------------------------------ task and service mode

/// A running task of `summarise` on `chan` (conversation `conv`) and a task delegation for it, scoped when `scope` is given.
async fn task_token(w: &W, scope: Option<&kubeclaw_broker::TargetScope>) -> (String, Uuid) {
    let task = common::create_task_row(
        &w.pool,
        PrincipalId(w.user),
        CHAN,
        "conv",
        "summarise",
        &Uuid::new_v4().to_string(),
        None,
    )
    .await;
    let scope = match scope {
        Some(s) => kubeclaw_broker::ScopeClaim::Scoped {
            root: task.id.0,
            scope: Arc::new(s.clone()),
        },
        None => kubeclaw_broker::ScopeClaim::Unscoped,
    };
    let c = DelegationClaims {
        cid: None,
        mode: DelegationMode::Task,
        turn_id: None,
        epoch: Some(0),
        task_id: Some(task.id.0.to_string()),
        scope,
        ..turn_claims(w.user)
    };
    (
        w.ring
            .mint_delegation(&c, Duration::from_secs(120))
            .unwrap(),
        task.id.0,
    )
}

/// A turn delegation of `u` with `via` (a turn-mode delegation is bound to a call opened on the live turn).
fn turn_token_via(w: &W, via: &str, hops: Option<u8>) -> String {
    let mut c = turn_claims(w.user);
    c.via = via.into();
    c.guard_hops = hops;
    common::bind_call(&w.live, &mut c);
    w.ring
        .mint_delegation(&c, Duration::from_secs(120))
        .unwrap()
}

/// One `tools/call` of `echo__echo` under `token`: the status and the `result` member.
async fn call_as(w: &W, token: &str) -> (u16, Value) {
    let (status, body) = call_raw(w.addr, token.to_string()).await;
    let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    (status, v["result"].clone())
}

/// `guard` declares both hooks with the same config.
fn both(name: &'static str, cfg: Value, granted: bool) -> [GuardDef; 2] {
    [
        GuardDef {
            name,
            hook: CALL,
            cfg: cfg.clone(),
            granted,
            uses: json!({}),
        },
        GuardDef {
            name,
            hook: RESULT,
            cfg,
            granted,
            uses: json!({}),
        },
    ]
}
/// `guard` passes both its `on_tool_call` and its `on_tool_result`.
fn passes_both(cap: FakeCapability, guard: &str) -> FakeCapability {
    passes(cap, guard).with_endpoint_answer(
        &ep(guard),
        CALL,
        CallResult {
            content: json!([]),
            is_error: false,
            structured_content: None,
        },
        None,
    )
}
/// The guards dialled for `hook`, by name.
fn dialled(w: &W, hook: &str) -> std::collections::BTreeSet<String> {
    w.fake
        .calls()
        .into_iter()
        .filter(|(_, _, t)| t == hook)
        .map(|(e, _, _)| {
            e.trim_start_matches("http://")
                .trim_end_matches(":8080/mcp")
                .to_string()
        })
        .collect()
}
/// The `on_tool_call` arguments `guard` received (they carry `arguments`).
fn call_hook_args(w: &W, guard: &str) -> Vec<Value> {
    w.fake
        .arguments()
        .into_iter()
        .filter(|(e, a)| e == &ep(guard) && a.get("arguments").is_some())
        .map(|(_, a)| a)
        .collect()
}
#[derive(Clone, Copy, Debug)]
enum Mode {
    User,
    Task,
    Service,
}
async fn token_for(w: &W, mode: Mode) -> String {
    match mode {
        Mode::User => w.turn_token.clone(),
        Mode::Task => task_token(w, None).await.0,
        Mode::Service => w.service_token.clone(),
    }
}
async fn svc_summarise(w: &W) -> Uuid {
    sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'svc:summarise'"#)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn result_and_call_phases_select_the_same_guards() {
    struct Case {
        label: &'static str,
        guards: Vec<GuardDef>,
        mode: Mode,
        service_guards_off: bool,
        /// a `granted` guard bound to `svc:summarise` through a role binding
        bind_service: Option<&'static str>,
        want: &'static [&'static str],
    }
    let case = |label, guards: Vec<[GuardDef; 2]>, mode, want| Case {
        label,
        guards: guards.into_iter().flatten().collect(),
        mode,
        service_guards_off: false,
        bind_service: None,
        want,
    };
    let all = || json!({"scope": "all"});
    let cases = vec![
        case(
            "all, user",
            vec![both("ga", all(), false)],
            Mode::User,
            &["ga"],
        ),
        case(
            "all, task",
            vec![both("ga", all(), false)],
            Mode::Task,
            &["ga"],
        ),
        case(
            "all, service",
            vec![both("ga", all(), false)],
            Mode::Service,
            &["ga"],
        ),
        case(
            "granted without the grant",
            vec![both("gb", json!({}), false)],
            Mode::User,
            &[],
        ),
        case(
            "granted with the grant",
            vec![both("gb", json!({}), true)],
            Mode::User,
            &["gb"],
        ),
        case(
            "the caller's own guard and a name with its prefix",
            vec![
                both("summarise", all(), false),
                both("summarise_x", all(), false),
            ],
            Mode::User,
            &["summarise_x"],
        ),
        Case {
            bind_service: Some("gb"),
            ..case(
                "granted, bound for the service",
                vec![both("gb", json!({}), false)],
                Mode::Service,
                &["gb"],
            )
        },
        case(
            "granted, unbound for the service",
            vec![both("gb", json!({}), false)],
            Mode::Service,
            &[],
        ),
        Case {
            service_guards_off: true,
            ..case(
                "service guards off, service",
                vec![both("ga", all(), false)],
                Mode::Service,
                &[],
            )
        },
        Case {
            service_guards_off: true,
            ..case(
                "service guards off, user",
                vec![both("ga", all(), false)],
                Mode::User,
                &["ga"],
            )
        },
    ];
    for c in cases {
        let mut fake = base();
        for g in &c.guards {
            fake = passes_both(fake, g.name);
        }
        let w = world_opts(
            Opts {
                grant_callee: true,
                service_guards_off: c.service_guards_off,
                ..Opts::default()
            },
            &c.guards,
            fake,
        )
        .await;
        if let Some(g) = c.bind_service {
            let svc = svc_summarise(&w).await.to_string();
            common::grant_role(&w.pool, "user", &svc, "invoke", &format!("capability:{g}")).await;
        }
        let token = token_for(&w, c.mode).await;
        let (status, r) = call_as(&w, &token).await;
        assert_eq!(
            (status, r["isError"].clone()),
            (200, json!(false)),
            "{}: {r}",
            c.label
        );
        let want: std::collections::BTreeSet<String> =
            c.want.iter().map(|s| s.to_string()).collect();
        assert_eq!(dialled(&w, CALL), want, "{}: the call phase", c.label);
        assert_eq!(
            dialled(&w, RESULT),
            want,
            "{}: the result phase selects as the call phase",
            c.label
        );
    }
}

#[tokio::test]
async fn the_result_input_carries_the_nested_members_in_each_mode() {
    let guards: Vec<GuardDef> = both("ga", json!({"scope": "all"}), false)
        .into_iter()
        .collect();
    let w = world(&guards, passes_both(base(), "ga")).await;
    let scope =
        kubeclaw_broker::TargetScope::parse(&json!({"targets": [{"host": "A.example.test"}]}))
            .unwrap();
    let (scoped, task_id) = task_token(&w, Some(&scope)).await;
    common::insert_tool(&w.pool, "scan").await;
    sqlx::query("UPDATE tool_manifest SET uses = $1 WHERE name = 'scan'")
        .bind(json!({"capabilities": ["echo"]}))
        .execute(&w.pool)
        .await
        .unwrap();
    let tool_caller = turn_token_via(&w, "tool:scan", None);
    let mut without_caller = meta_args(false);
    without_caller
        .as_object_mut()
        .unwrap()
        .remove("calling_capability");
    let mut with_scope = meta_args(false);
    with_scope["task_id"] = json!(task_id.to_string());
    with_scope["target_scope"] = scope.canonical_json();
    let cases = [
        ("user", w.turn_token.clone(), meta_args(false)),
        ("task, scoped", scoped, with_scope),
        (
            "task, unscoped",
            task_token(&w, None).await.0,
            meta_args(false),
        ),
        ("service", w.service_token.clone(), meta_args(false)),
        ("a tool caller", tool_caller, without_caller),
    ];
    for (i, (label, token, want)) in cases.into_iter().enumerate() {
        let (status, r) = call_as(&w, &token).await;
        assert_eq!(
            (status, r["isError"].clone()),
            (200, json!(false)),
            "{label}: {r}"
        );
        let sent = hook_args(&w, "ga");
        assert_eq!(sent.len(), i + 1, "{label}");
        let got = &sent[i];
        assert_eq!(got, &want, "{label}");
        kubeclaw_proto::validate(SchemaKind::HookOnToolResultArgs, got)
            .unwrap_or_else(|e| panic!("{label}: the nested input is pinned to the schema: {e:?}"));
        // the scope members are the call phase's, member for member
        let seen = &call_hook_args(&w, "ga")[i];
        assert_eq!(
            (got.get("task_id"), got.get("target_scope")),
            (seen.get("task_id"), seen.get("target_scope")),
            "{label}"
        );
    }
}

#[tokio::test]
async fn include_content_gates_content_and_structured_content() {
    let w = world(
        &[
            rg("gi", json!({"include_content": true})),
            rg("gm", json!({})),
        ],
        passes(passes(callee(marked()), "gi"), "gm"),
    )
    .await;
    let (status, r) = call(&w).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(
        r["structuredContent"],
        json!({"k": MARK, MARK: 1}),
        "a pass forwards it: {r}"
    );
    let opted = &hook_args(&w, "gi")[0];
    assert_eq!(opted["content"], json!(marked().content));
    assert_eq!(opted["structured_content"], json!({"k": MARK, MARK: 1}));
    let meta = &hook_args(&w, "gm")[0];
    assert_eq!(meta, &meta_args(false), "metadata only");
    assert!(!meta.to_string().contains(MARK), "{meta}");
    for a in [opted, meta] {
        kubeclaw_proto::validate(SchemaKind::HookOnToolResultArgs, a)
            .expect("pinned to the schema");
    }
}

#[tokio::test]
async fn a_guard_without_include_content_still_denies_and_replaces() {
    let w = world(&[rg("gm", json!({}))], denies(callee(marked()), "gm")).await;
    let (status, r) = call(&w).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(
        r,
        json!({"content": [{"type": "text", "text": "tool result withheld by gm"}], "isError": true})
    );
    assert!(!hook_args(&w, "gm")[0].to_string().contains(MARK));
    let w = world(
        &[rg("gm", json!({}))],
        replaces(callee(marked()), "gm", "R"),
    )
    .await;
    let (_, r) = call(&w).await;
    assert_eq!(
        r,
        json!({"content": [{"type": "text", "text": "R"}], "isError": false})
    );
}

/// The delegation `who` received for its `hook` call, verified.
fn hook_delegation(w: &W, who: &str, hook: &str) -> DelegationClaims {
    let d = w
        .fake
        .calls_with_delegation()
        .into_iter()
        .rev()
        .find(|((e, _, t), _)| e == &ep(who) && t == hook)
        .and_then(|(_, d)| d)
        .unwrap_or_else(|| panic!("{who} got no delegation for {hook}"));
    w.ring.verify_delegation(&d).unwrap()
}

#[tokio::test]
async fn the_result_guard_gets_the_same_delegations_as_the_call_guard() {
    let mut guards: Vec<GuardDef> = both("gb", json!({}), true).into_iter().collect();
    guards.extend(both("ga", json!({"scope": "all"}), false));
    for g in &mut guards {
        g.uses = json!({"llm": true});
    }
    let w = world(&guards, passes_both(passes_both(base(), "gb"), "ga")).await;
    let ga_svc = common::seed_service_principal(&w.pool, "ga").await;
    let (_, r) = call(&w).await;
    assert_eq!(r["isError"], false, "{r}");
    let b = hook_delegation(&w, "gb", RESULT);
    assert_eq!(
        (
            b.mode,
            b.sub.as_str(),
            b.via.as_str(),
            b.depth,
            b.guard_hops
        ),
        (
            DelegationMode::Turn,
            w.user.to_string().as_str(),
            "capability:gb",
            2,
            Some(1)
        ),
        "a child of the caller's delegation: same user, depth + 1, hops + 1"
    );
    assert_eq!(
        (b.turn_id.as_deref(), b.channel_instance.as_deref()),
        (Some("t1"), Some(CHAN))
    );
    let a = hook_delegation(&w, "ga", RESULT);
    assert_eq!(
        (
            a.mode,
            a.sub.as_str(),
            a.via.as_str(),
            a.depth,
            a.epoch,
            a.guard_hops
        ),
        (
            DelegationMode::Service,
            ga_svc.0.to_string().as_str(),
            "capability:ga",
            1,
            Some(0),
            Some(1)
        )
    );
    // the call phase handed each guard the same shape
    for g in ["ga", "gb"] {
        let (c, r) = (hook_delegation(&w, g, CALL), hook_delegation(&w, g, RESULT));
        assert_eq!(
            (
                c.mode,
                c.sub,
                c.via,
                c.depth,
                c.epoch,
                c.guard_hops,
                c.turn_id,
                c.channel_instance
            ),
            (
                r.mode,
                r.sub,
                r.via,
                r.depth,
                r.epoch,
                r.guard_hops,
                r.turn_id,
                r.channel_instance
            ),
            "{g}"
        );
    }
}

#[tokio::test]
async fn the_callers_own_guard_never_sees_its_own_result_and_a_callee_that_is_a_guard_is_judged() {
    // `summarise` (the caller) would deny its own call's result: never asked
    let w = world(&[rg("summarise", json!({}))], denies(base(), "summarise")).await;
    let (_, r) = call(&w).await;
    assert_eq!(
        r,
        json!({"content": [{"type": "text", "text": "echoed"}], "isError": false})
    );
    assert_eq!((guard_dials(&w, "summarise"), callee_dials(&w)), (0, 1));
    // `echo` (the callee) declares the hook: it judges the result of its own tool
    let w = world(&[rg("echo", json!({}))], denies(base(), "echo")).await;
    let (_, r) = call(&w).await;
    assert_eq!(
        r,
        json!({"content": [{"type": "text", "text": "tool result withheld by echo"}], "isError": true})
    );
    assert_eq!((guard_dials(&w, "echo"), callee_dials(&w)), (1, 1));
}

async fn tool_invocation_tokens(w: &W) -> f64 {
    sqlx::query_scalar(
        "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'tool_invocation'",
    )
    .bind(w.user)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn two_result_guards_spend_no_extra_nested_budget_or_quota() {
    for n in [0usize, 1, 3] {
        let names = ["ra", "rb", "rc"];
        let guards: Vec<GuardDef> = names[..n].iter().map(|g| rg(g, json!({}))).collect();
        let fake = names[..n].iter().fold(base(), |f, g| passes(f, g));
        let w = world(&guards, fake).await;
        sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'tool_invocation', 5, 5, 0)")
            .bind(w.user)
            .execute(&w.pool)
            .await
            .unwrap();
        let (tokens, nested) = (
            tool_invocation_tokens(&w).await,
            w.live.nested_calls("t1").unwrap(),
        );
        let (_, r) = call(&w).await;
        assert_eq!(r["isError"], false, "{n}: {r}");
        assert_eq!(
            names[..n].iter().map(|g| guard_dials(&w, g)).sum::<usize>(),
            n,
            "{n}: every guard ran"
        );
        assert_eq!(
            tokens - tool_invocation_tokens(&w).await,
            1.0,
            "{n} guards: one quota unit"
        );
        assert_eq!(
            w.live.nested_calls("t1").unwrap() - nested,
            1,
            "{n} guards: one nested-call unit"
        );
    }
}

/// Two `all` result guards that each call `/mcp` through the delegation their result hook was handed: hops 1 and 2 are judged, hop 3 is
/// refused, and every judged call finishes.
#[tokio::test]
async fn result_guards_calling_mcp_stop_at_the_hop_limit() {
    let uses = json!({"capabilities": ["echo"]});
    let guards = [
        GuardDef {
            uses: uses.clone(),
            ..rg("ga", json!({}))
        },
        GuardDef {
            uses,
            ..rg("gb", json!({}))
        },
    ];
    let w = world(&guards, passes(passes(base(), "ga"), "gb")).await;
    for g in ["ga", "gb"] {
        let id = common::seed_service_principal(&w.pool, g).await;
        common::grant_role(
            &w.pool,
            "user",
            &id.0.to_string(),
            "invoke",
            "capability:echo",
        )
        .await;
    }
    let deleg = |w: &W, who: &str| -> String {
        w.fake
            .calls_with_delegation()
            .into_iter()
            .rev()
            .find(|((e, _, t), _)| e == &ep(who) && t == RESULT)
            .and_then(|(_, d)| d)
            .unwrap_or_else(|| panic!("{who} got no delegation"))
    };
    let hops = |w: &W, who: &str| hook_delegation(w, who, RESULT).guard_hops;
    // the summarise service call (no hops) is judged by both; each is handed hops 1
    let (_, r) = call_as(&w, &w.service_token).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!((hops(&w, "ga"), hops(&w, "gb")), (Some(1), Some(1)));
    // ga calls /mcp through its hop-1 delegation: judged by gb only (ga skips itself), which is handed hops 2
    let (a0, b0) = (guard_dials(&w, "ga"), guard_dials(&w, "gb"));
    let (_, r) = call_as(&w, &deleg(&w, "ga")).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(
        (guard_dials(&w, "ga") - a0, guard_dials(&w, "gb") - b0),
        (0, 1)
    );
    assert_eq!(hops(&w, "gb"), Some(2));
    // gb calls through its hop-2 delegation: judged by ga, which is handed hops 3
    let (_, r) = call_as(&w, &deleg(&w, "gb")).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(hops(&w, "ga"), Some(3));
    // ga calls through its hop-3 delegation: refused before any guard runs, nothing dialled
    let (dials, callee) = (
        guard_dials(&w, "ga") + guard_dials(&w, "gb"),
        callee_dials(&w),
    );
    let (status, r) = call_as(&w, &deleg(&w, "ga")).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(
        r["content"][0]["text"], "guard_chain_too_deep: the guard call chain is too deep",
        "{r}"
    );
    assert_eq!(
        (
            guard_dials(&w, "ga") + guard_dials(&w, "gb"),
            callee_dials(&w)
        ),
        (dials, callee)
    );
}

// ------------------------------------------------------------------------------------------------ notices

const NOTICE: &str = "NOTICEMARK from the guard";

/// Every log line of this binary at INFO and above (the level the coordinator ships with; hook-authored text is DEBUG-only by the
/// native notice rule), captured from the first call on.
fn captured_log() -> String {
    String::from_utf8_lossy(&common::shared_log_buf().lock().unwrap()).into_owned()
}
fn notices_dropped() -> f64 {
    kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| {
            l.strip_prefix("kubeclaw_gateway_nested_result_notices_dropped_total ")
                .and_then(|r| r.trim().parse::<f64>().ok())
        })
        .unwrap_or(0.0)
}

#[tokio::test]
async fn a_nested_result_notice_is_dropped_and_counted_in_every_mode() {
    let _ = captured_log();
    for mode in [Mode::User, Mode::Task, Mode::Service] {
        for verdict in ["pass", "replace", "deny"] {
            let (content, meta) = match verdict {
                "pass" => (json!([]), json!({"kubeclaw/notice": NOTICE})),
                "replace" => (
                    json!([{"type": "text", "text": "R"}]),
                    json!({"kubeclaw/notice": NOTICE, "kubeclaw/verdict": "replace"}),
                ),
                _ => (
                    json!([]),
                    json!({"kubeclaw/notice": NOTICE, "kubeclaw/verdict": "deny"}),
                ),
            };
            let w = world(
                &[rg("gn", json!({}))],
                result_answer(base(), "gn", content, false, Some(meta)),
            )
            .await;
            let token = token_for(&w, mode).await;
            let before = notices_dropped();
            let (status, body) = call_raw(w.addr, token).await;
            // exact: no other test of this binary attaches a notice
            assert_eq!(
                notices_dropped() - before,
                1.0,
                "{mode:?} {verdict}: one notice, counted once"
            );
            assert_eq!(status, 200, "{mode:?} {verdict}: {body}");
            assert_eq!(
                guard_dials(&w, "gn"),
                1,
                "{mode:?} {verdict}: positive control, the guard answered"
            );
            assert!(!body.contains("NOTICEMARK"), "{mode:?} {verdict}: {body}");
            let want = match verdict {
                "pass" => "echoed",
                "replace" => "R",
                _ => "tool result withheld by gn",
            };
            let r: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                texts(&r["result"]),
                vec![want.to_string()],
                "{mode:?} {verdict}"
            );
            let rows: i64 = sqlx::query_scalar(
                "SELECT (SELECT count(*) FROM hook_notice) + (SELECT count(*) FROM task_event_outbox)",
            )
            .fetch_one(&w.pool)
            .await
            .unwrap();
            assert_eq!(rows, 0, "{mode:?} {verdict}: no notice row or outbox entry");
        }
    }
    // positive control: a line the same hook path logs reaches the capture (a non-string notice is warned about with its guard's name)
    let w = world(
        &[rg("gnlog", json!({}))],
        result_answer(
            base(),
            "gnlog",
            json!([]),
            false,
            Some(json!({"kubeclaw/notice": 42})),
        ),
    )
    .await;
    let (status, r) = call(&w).await;
    assert_eq!(status, 200, "{r}");
    let log = captured_log();
    assert!(
        log.lines()
            .any(|l| l.contains("hook notice ignored") && l.contains("gnlog")),
        "positive control: the capture holds this binary's gateway log lines"
    );
    assert!(
        !log.contains("NOTICEMARK"),
        "a notice's text is never logged"
    );
}

/// A capability that declares only `on_tool_result` is a guard of the nested result phase: a `/mcp` call it makes with its own
/// service token (or a task delegation fetched with it) carries no hop count, so it is refused `guard_hops_required` like an
/// `on_tool_call` guard's; only the delegation its hook was handed (hops counted, `guard_chain_too_deep` above the limit) gets through.
/// Without this two result guards that call `/mcp` while judging would trigger each other without bound.
#[tokio::test]
async fn result_only_guards_calling_mcp_with_their_own_tokens_are_refused_guard_hops_required() {
    let uses = json!({"capabilities": ["echo"]});
    let guards = [
        GuardDef {
            uses: uses.clone(),
            ..rg("ga", json!({}))
        },
        GuardDef {
            uses,
            ..rg("gb", json!({}))
        },
    ];
    let w = world(&guards, passes(passes(base(), "ga"), "gb")).await;
    let mut own = HashMap::new();
    for g in ["ga", "gb"] {
        let id = common::seed_service_principal(&w.pool, g).await;
        common::grant_role(
            &w.pool,
            "user",
            &id.0.to_string(),
            "invoke",
            "capability:echo",
        )
        .await;
        let mut c = service_claims(id.0);
        c.via = format!("capability:{g}");
        own.insert(
            g,
            (
                id,
                w.ring
                    .mint_delegation(&c, Duration::from_secs(120))
                    .unwrap(),
            ),
        );
    }
    // the judged call: both result guards run and are handed hop-1 delegations
    let (_, r) = call(&w).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(
        (
            hook_delegation(&w, "ga", RESULT).guard_hops,
            hook_delegation(&w, "gb", RESULT).guard_hops
        ),
        (Some(1), Some(1))
    );
    let refused_rows = |w: &W| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authz_audit WHERE reason = 'guard_hops_required' AND verdict = 'deny'")
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    for g in ["ga", "gb"] {
        // its own service token: refused before any guard and before the dial
        let (dials, callee) = (
            guard_dials(&w, "ga") + guard_dials(&w, "gb"),
            callee_dials(&w),
        );
        let (status, body) = call_raw(w.addr, own[g].1.clone()).await;
        assert_eq!(status, 403, "{g}: {body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("guard_hops_required: "),
            "{g}: {v}"
        );
        assert_eq!(
            (
                guard_dials(&w, "ga") + guard_dials(&w, "gb"),
                callee_dials(&w)
            ),
            (dials, callee),
            "{g}"
        );
        // a task delegation fetched with its own token (depth 1, its own `via`, no hops): refused the same way
        let task = common::create_task_row(
            &w.pool,
            PrincipalId(w.user),
            CHAN,
            "conv",
            g,
            &Uuid::new_v4().to_string(),
            None,
        )
        .await;
        let c = DelegationClaims {
            cid: None,
            mode: DelegationMode::Task,
            turn_id: None,
            epoch: Some(0),
            task_id: Some(task.id.0.to_string()),
            via: format!("capability:{g}"),
            ..turn_claims(w.user)
        };
        let (status, body) = call_raw(
            w.addr,
            w.ring
                .mint_delegation(&c, Duration::from_secs(120))
                .unwrap(),
        )
        .await;
        assert_eq!(status, 403, "{g} task: {body}");
        assert!(body.contains("guard_hops_required: "), "{g} task: {body}");
    }
    assert_eq!(refused_rows(&w).await, 4, "each refusal is audited");
    // twins: the delegation the hook was handed passes the gate; a caller that declares no guard hook needs no hops
    let handed = w
        .fake
        .calls_with_delegation()
        .into_iter()
        .rev()
        .find(|((e, _, t), _)| e == &ep("ga") && t == RESULT)
        .and_then(|(_, d)| d)
        .unwrap();
    let (status, r) = call_as(&w, &handed).await;
    assert_eq!((status, r["isError"].clone()), (200, json!(false)), "{r}");
    let (status, r) = call_as(&w, &w.service_token).await;
    assert_eq!((status, r["isError"].clone()), (200, json!(false)), "{r}");
}

// ------------------------------------------------------------------------------------------------ deadline, size and structured content

const UNAVAILABLE: &str = "tool result withheld: guard gr unavailable";
const DENIED: &str = "tool result withheld by gr";

fn withheld_text(t: &str) -> Value {
    json!({"content": [{"type": "text", "text": t}], "isError": true})
}
fn echoed() -> Value {
    json!({"content": [{"type": "text", "text": "echoed"}], "isError": false})
}
async fn world_deadline(deadline: Duration, guards: &[GuardDef], fake: FakeCapability) -> W {
    world_opts(
        Opts {
            deadline: Some(deadline),
            grant_callee: true,
            ..Opts::default()
        },
        guards,
        fake,
    )
    .await
}
/// One timed call of `echo__echo`.
async fn timed_call(w: &W) -> (u16, Value, Duration) {
    let started = std::time::Instant::now();
    let (status, r) = call(w).await;
    (status, r, started.elapsed())
}

/// The dial may run to one second before the request deadline: a callee that answers late leaves the guards less than their
/// budget, and the result phase's stretch gives it back. Slack: the 3.5 s callee is 1.5 s inside the dial's 5 s bound; the guard's
/// 4 s answer is 2 s inside its 6 s budget and ends 1.5 s past the base deadline (what the stretch must cover).
#[tokio::test]
async fn a_callee_answer_at_the_deadline_still_gets_its_guard_time() {
    let slow_callee = || base().with_delay(&ep("echo"), Duration::from_millis(3500));
    // control: with no result guard, the answer 2.5 s inside the 6 s deadline reaches the caller
    let w = world_deadline(Duration::from_secs(6), &[], slow_callee()).await;
    let (status, r, _) = timed_call(&w).await;
    assert_eq!((status, r), (200, echoed()));
    // a guard (6 s budget) that takes 4 s after it: past the base deadline, so only the stretch lets its verdict apply
    let fake = denies(slow_callee(), "gr").with_delay(&ep("gr"), Duration::from_secs(4));
    let w = world_deadline(
        Duration::from_secs(6),
        &[rg("gr", json!({"budget_secs": 6}))],
        fake,
    )
    .await;
    let (status, r, took) = timed_call(&w).await;
    assert_eq!(status, 200, "the verdict, not gateway_timeout: {r}");
    assert_eq!(r, withheld_text(DENIED));
    assert!(
        took > Duration::from_millis(7500),
        "positive control: the guard answered past the base deadline: {took:?}"
    );
    assert_eq!((guard_dials(&w, "gr"), callee_dials(&w)), (1, 1));
}

/// A guard that takes longer than the whole request deadline, inside its own budget, still has its verdict applied. Slack: the 4.5 s
/// answer ends 1.5 s past the 3 s base deadline and far inside the 30 s budget.
#[tokio::test]
async fn a_slow_guard_inside_its_budget_returns_its_verdict_not_a_gateway_timeout() {
    let fake = denies(base(), "gr").with_delay(&ep("gr"), Duration::from_millis(4500));
    let w = world_deadline(
        Duration::from_secs(3),
        &[rg("gr", json!({"budget_secs": 30}))],
        fake,
    )
    .await;
    let (status, r, took) = timed_call(&w).await;
    assert_eq!(status, 200, "not a 504: {r}");
    assert_eq!(r, withheld_text(DENIED));
    assert!(
        took > Duration::from_millis(4500),
        "positive control: the guard outlasted the base deadline: {took:?}"
    );
}

/// A guard over its budget, after a callee that answered just inside the deadline, is a closed failure (withheld, not a 504) or,
/// with `on_error: open`, skipped; either way the call ends at the guard's budget, not at the stretched deadline. Slack: the 3.5 s
/// callee is 1.5 s inside the dial's 5 s bound; the budget ends at about 7.5 s, 1.5 s past the 6 s base deadline, 3.5 s before the
/// upper bound and well before the 14 s stretched deadline or the guard's 30 s answer.
#[tokio::test]
async fn a_guard_over_its_budget_is_a_closed_failure_and_the_call_ends_cleanly() {
    for open in [false, true] {
        let mut cfg = json!({"budget_secs": 4});
        if open {
            cfg["on_error"] = json!("open");
        }
        let fake = passes(base(), "gr")
            .with_delay(&ep("echo"), Duration::from_millis(3500))
            .with_delay(&ep("gr"), Duration::from_secs(30));
        let w = world_deadline(Duration::from_secs(6), &[rg("gr", cfg)], fake).await;
        let (status, r, took) = timed_call(&w).await;
        assert_eq!(status, 200, "open={open}: a clean result, not a 504: {r}");
        let want = if open {
            echoed()
        } else {
            withheld_text(UNAVAILABLE)
        };
        assert_eq!(r, want, "open={open}");
        assert!(
            took > Duration::from_millis(7500),
            "open={open}: positive control, the guard's budget ran past the base deadline: {took:?}"
        );
        assert!(
            took < Duration::from_secs(11),
            "open={open}: ended at the guard's budget, not the guard's answer or the stretched deadline: {took:?}"
        );
        let rows = guard_rows(&w).await;
        if open {
            assert!(rows.is_empty(), "{rows:?}");
        } else {
            assert_eq!(rows, vec![row("guard:gr", "deny", "result_guard_failed")]);
        }
    }
}

/// `notifications/cancelled` for the call's own id while its result guard runs: the call ends at once as cancelled, the callee is
/// not dialled again, and the in-flight entry is gone (the same id, called again, is registered and cancellable again).
#[tokio::test]
async fn a_dropped_call_refunds_the_stretch() {
    let fake = passes(base(), "gr").with_delay(&ep("gr"), Duration::from_secs(20));
    let w = world(&[rg("gr", json!({"budget_secs": 30}))], fake).await;
    for attempt in 1..=2usize {
        let started = std::time::Instant::now();
        let pending = tokio::spawn(call_raw(w.addr, w.turn_token.clone()));
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while guard_dials(&w, "gr") < attempt {
            assert!(
                std::time::Instant::now() < until,
                "attempt {attempt}: the guard was never asked"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let cancel = reqwest::Client::new()
            .post(format!("http://{}/mcp", w.addr))
            .header("x-kubeclaw-delegation", w.turn_token.clone())
            .json(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 7}}))
            .send()
            .await
            .unwrap();
        assert_eq!(cancel.status().as_u16(), 202);
        let (status, body) = pending.await.unwrap();
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(status, 200, "attempt {attempt}: {body}");
        assert_eq!(
            v["result"],
            json!({"content": [{"type": "text", "text": "the caller cancelled the call"}], "isError": true}),
            "attempt {attempt}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "attempt {attempt}: ended by the cancel, not by the guard: {:?}",
            started.elapsed()
        );
        assert_eq!(
            callee_dials(&w),
            attempt,
            "attempt {attempt}: one dial per call, never again"
        );
    }
}

/// A tool declared with a timeout longer than the client default stretches the deadline for its dial, and the result guards stretch
/// it again for their own time: a callee that answers past the base deadline, then a guard that takes longer than what is left.
#[tokio::test]
async fn a_callee_answer_longer_than_the_default_timeout_keeps_both_stretches() {
    let extended_world = |guards: Vec<GuardDef>, fake: FakeCapability| async move {
        let w = world_opts(
            Opts {
                deadline: Some(Duration::from_secs(3)),
                grant_callee: true,
                // above the fake client's 120 s default, so a declared 200 s is an extended call
                tool_max: Some(Duration::from_secs(300)),
                ..Opts::default()
            },
            &guards,
            fake,
        )
        .await;
        sqlx::query("UPDATE capability_manifest SET tool_timeouts = $1 WHERE name = 'echo'")
            .bind(json!({"echo": 200}))
            .execute(&w.pool)
            .await
            .unwrap();
        w
    };
    let slow_callee = || base().with_delay(&ep("echo"), Duration::from_millis(3500));
    // control: the dial's own stretch carries the answer past the 3 s base deadline
    let w = extended_world(vec![], slow_callee()).await;
    let (status, r, _) = timed_call(&w).await;
    assert_eq!((status, r), (200, echoed()));
    // then a guard that takes 4.5 s of its 6 s budget, 1.5 s longer than the 3 s the request has left after the dial
    let fake = denies(slow_callee(), "gr").with_delay(&ep("gr"), Duration::from_millis(4500));
    let w = extended_world(vec![rg("gr", json!({"budget_secs": 6}))], fake).await;
    let (status, r, took) = timed_call(&w).await;
    assert_eq!(status, 200, "not a 504: {r}");
    assert_eq!(r, withheld_text(DENIED));
    assert!(
        took > Duration::from_millis(8000),
        "positive control: both waits ran past what one deadline gave: {took:?}"
    );
    assert!(
        took < Duration::from_secs(12),
        "both stretches refunded: the call ends when the guard answers: {took:?}"
    );
}

/// An `own_runs` result guard is never shown a nested result (a nested call is no inner call of a run) and its budget does not stretch
/// the request deadline. `gr` (`all`) has a 1 s budget when the stretch is read, before the dial; while the callee holds the dial its
/// budget is raised to 30 s, so the phase waits for its answer after 14 s: past the 7 s base deadline plus the 2 s stretch `gr` earned,
/// so the call ends in a 504 unless another row's budget stretched the deadline. The control makes `own` an `all` row: its 60 s budget
/// then carries `gr`'s answer. The unit test of `max_gateway_guard_budget` pins the helper; this one pins that the gateway uses it.
///
/// Margins: the dial is bounded by what is left of the deadline less 1 s and refused under 2 s, so the work before the dial has 4 s
/// (the poll waits that long); `gr` answers 5 s after the unstretched deadline (9 s) and 106 s inside the control's stretched one.
#[tokio::test]
async fn an_own_runs_guard_gets_no_nested_result_and_no_deadline_stretch() {
    for own_scope in ["own_runs", "all"] {
        let dial = Arc::new(Gate::new());
        let fake = passes(denies(base(), "gr"), "own")
            .with_delay(&ep("gr"), Duration::from_secs(14))
            .with_wait_for("echo", dial.clone());
        let own = GuardDef {
            name: "own",
            hook: RESULT,
            cfg: json!({"scope": own_scope, "budget_secs": 60}),
            granted: true,
            uses: json!({}),
        };
        let w = world_deadline(
            Duration::from_secs(7),
            &[rg("gr", json!({"budget_secs": 1})), own],
            fake,
        )
        .await;
        let pending = tokio::spawn(call_raw(w.addr, w.turn_token.clone()));
        let until = std::time::Instant::now() + Duration::from_secs(4);
        while callee_dials(&w) == 0 {
            assert!(
                std::time::Instant::now() < until,
                "{own_scope}: the callee was never dialled"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        sqlx::query("UPDATE capability_manifest SET hook_config = jsonb_set(hook_config, '{kubeclaw.on_tool_result,budget_secs}', '30') WHERE name = 'gr'")
            .execute(&w.pool)
            .await
            .unwrap();
        dial.open();
        let (status, body) = pending.await.unwrap();
        let own_rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM authz_audit WHERE resource = 'capability:own'",
        )
        .fetch_one(&w.pool)
        .await
        .unwrap();
        if own_scope == "own_runs" {
            assert_eq!(
                status, 504,
                "the deadline was not stretched by the own_runs row: {body}"
            );
            assert_eq!(guard_dials(&w, "own"), 0, "never shown the nested result");
            assert_eq!(own_rows, 0, "never authorized");
        } else {
            assert_eq!(status, 200, "control: the 60 s budget stretched it: {body}");
            let v: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["result"], withheld_text(DENIED));
            assert_eq!(guard_dials(&w, "own"), 1);
        }
        assert_eq!(guard_dials(&w, "gr"), 1, "{own_scope}");
    }
}

/// A result over the inline ceiling cannot be sent to a guard with `include_content`: that guard fails under its `on_error` (closed
/// withholds, open is skipped) and is never dialled, while a guard without `include_content` still judges the metadata.
#[tokio::test]
async fn a_result_over_the_inline_ceiling_follows_the_guards_on_error() {
    let big_text = format!("{MARK}{}", "x".repeat(8 * 1024 * 1024));
    let big = || callee(text(&big_text));
    let content = |cfg: Value| {
        let mut c = json!({"include_content": true});
        c.as_object_mut()
            .unwrap()
            .extend(cfg.as_object().unwrap().clone());
        c
    };
    // closed: withheld, and the metadata guard was asked all the same
    let w = world(
        &[rg("gc", content(json!({}))), rg("gm", json!({}))],
        passes(passes(big(), "gc"), "gm"),
    )
    .await;
    let (status, body) = call_raw(w.addr, w.turn_token.clone()).await;
    assert_eq!(status, 200);
    assert!(
        !body.contains(MARK),
        "the original never reaches the caller"
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["result"],
        withheld_text("tool result withheld: guard gc unavailable")
    );
    assert_eq!((guard_dials(&w, "gc"), guard_dials(&w, "gm")), (0, 1));
    assert_eq!(hook_args(&w, "gm"), vec![meta_args(false)]);
    assert_eq!(
        guard_rows(&w).await,
        vec![row("guard:gc", "deny", "result_guard_failed")]
    );
    // open: skipped; the metadata guard's deny decides
    let w = world(
        &[
            rg("go", content(json!({"on_error": "open"}))),
            rg("gm", json!({})),
        ],
        denies(passes(big(), "go"), "gm"),
    )
    .await;
    let (_, r) = call(&w).await;
    assert_eq!(r, withheld_text("tool result withheld by gm"));
    assert_eq!((guard_dials(&w, "go"), guard_dials(&w, "gm")), (0, 1));
    // open, and the metadata guard passes: the result reaches the caller whole
    let w = world(
        &[
            rg("go", content(json!({"on_error": "open"}))),
            rg("gm", json!({})),
        ],
        passes(passes(big(), "go"), "gm"),
    )
    .await;
    let (_, r) = call(&w).await;
    assert_eq!(texts(&r), vec![big_text.clone()]);
    assert_eq!((guard_dials(&w, "go"), guard_dials(&w, "gm")), (0, 1));
}

/// An opted-in guard is shown the `structuredContent` the caller would get (after the nested rules); a pass forwards that same value, a
/// replace never forwards it, and a result a withhold rule matched is shown to the guard in its withheld form.
#[tokio::test]
async fn structured_content_reaches_an_opted_in_guard_and_is_never_forwarded_after_a_replace() {
    let structured = || {
        callee(CallResult {
            content: json!([{"type": "text", "text": "t"}]),
            is_error: false,
            structured_content: Some(json!({"k": "a SECRET b", "n": 7, "deep": {"s": "SECRET"}})),
        })
    };
    let opted = || [rg("gr", json!({"include_content": true}))];
    // pass
    let w = world(&opted(), passes(structured(), "gr")).await;
    w.rules
        .install_rows(vec![nested_rule("redact-secret", "SECRET", "redact")]);
    let (_, r) = call(&w).await;
    let seen = hook_args(&w, "gr")[0]["structured_content"].clone();
    assert!(seen.is_object(), "{seen}");
    assert!(
        !seen.to_string().contains("SECRET"),
        "after the rules: {seen}"
    );
    assert_eq!(seen["n"], 7, "{seen}");
    assert_eq!(
        r["structuredContent"], seen,
        "a pass forwards what the guard saw, unchanged"
    );
    // replace
    let w = world(&opted(), replaces(structured(), "gr", "R")).await;
    w.rules
        .install_rows(vec![nested_rule("redact-secret", "SECRET", "redact")]);
    let (_, r) = call(&w).await;
    assert_eq!(
        r,
        json!({"content": [{"type": "text", "text": "R"}], "isError": false})
    );
    assert!(
        hook_args(&w, "gr")[0]["structured_content"].is_object(),
        "positive control: the guard was shown the structured content"
    );
    // a withhold rule hitting a key: the guard is shown the withheld form, with no structured content
    let keyed = || {
        callee(CallResult {
            content: json!([{"type": "text", "text": "t"}]),
            is_error: false,
            structured_content: Some(json!({"BLOCK": 1})),
        })
    };
    let w = world(&opted(), passes(keyed(), "gr")).await;
    w.rules
        .install_rows(vec![nested_rule("withhold-block", "BLOCK", "withhold")]);
    let (_, r) = call(&w).await;
    let seen = &hook_args(&w, "gr")[0];
    assert_eq!(
        seen["content"],
        json!([{"type": "text", "text": WITHHELD}]),
        "{seen}"
    );
    assert_eq!(seen["is_error"], true, "{seen}");
    assert!(seen.get("structured_content").is_none(), "{seen}");
    assert_eq!(
        r,
        json!({"content": [{"type": "text", "text": WITHHELD}], "isError": true, "_meta": {"kubeclaw/filtered": true}})
    );
}
