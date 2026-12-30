//! Nested `/mcp` results under the `on_tool_result` guards (docs/specs/2026-12-29-v2-nested-result-guards.md): the real gateway router
//! and a real Postgres, a `FakeCapability` answering per (endpoint, tool). Capabilities: `summarise` (the caller,
//! `uses.capabilities = ["echo"]`), `echo` (the callee, tool `echo`) and the guards, each at `http://<name>:8080/mcp`. User `u` holds
//! `capability:echo` (grants ∩ channel ceiling) on `chan`. User mode: every call here runs under a turn delegation of turn `t1`.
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
    }
}
/// An `all` call guard.
fn cg(name: &'static str) -> GuardDef {
    GuardDef {
        name,
        hook: CALL,
        cfg: json!({"scope": "all"}),
        granted: false,
    }
}

struct W {
    addr: std::net::SocketAddr,
    pool: PgPool,
    fake: Arc<FakeCapability>,
    hub: Arc<ActivityHub>,
    rules: Arc<OutputRules>,
    /// Keeps the activity entry of turn `t1` open.
    _entry: ActivityTurn,
    turn_token: String,
    _g: kubeclaw_test_support::Guard,
}

#[derive(Default)]
struct Opts {
    deadline: Option<Duration>,
    health: Option<CapabilityHealth>,
    grant_callee: bool,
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
    .with_service_guards(true);
    if let Some(d) = opts.deadline {
        state = state.with_mcp_deadline(d);
    }
    if let Some(h) = &opts.health {
        state = state.with_health(h.clone());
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
             VALUES ($1, $2, $3, '{}', ARRAY[$4], '{}', $5) \
             ON CONFLICT (name) DO UPDATE SET hooks = capability_manifest.hooks || EXCLUDED.hooks, \
             hook_config = capability_manifest.hook_config || EXCLUDED.hook_config",
        )
        .bind(gdef.name)
        .bind(format!("registry.example/{}@sha256:{}", gdef.name, "0".repeat(64)))
        .bind(ep(gdef.name))
        .bind(gdef.hook)
        .bind(json!({ gdef.hook: gdef.cfg }))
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
    W {
        addr,
        pool,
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
    json!({"tool": "echo__echo", "source": "capability", "is_error": is_error, "turn_kind": "gateway",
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
    // a replacement a withhold rule matches becomes the fixed withheld result
    let w = world(&[rg("gr", json!({}))], replaces(base(), "gr", "c BLOCK d")).await;
    w.rules
        .install_rows(vec![nested_rule("withhold-block", "BLOCK", "withhold")]);
    let (_, r) = call(&w).await;
    assert_eq!(
        r,
        json!({"content": [{"type": "text", "text": WITHHELD}], "isError": true})
    );
    // control: without the rule the replacement stands
    let w = world(&[rg("gr", json!({}))], replaces(base(), "gr", "c BLOCK d")).await;
    let (_, r) = call(&w).await;
    assert_eq!(texts(&r), vec!["c BLOCK d".to_string()]);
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
            json!({"content": [{"type": "text", "text": WITHHELD}], "isError": true}),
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
