//! Per-user capability credentials through the REAL turn loop (spec 2026-10-18 section 7): `HttpMcpClient` against a wiremock MCP
//! server so the real header and `_meta` are observed; a `FakeCapability` variant for the health invariant.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::{
    done, grant_both, insert_channel, insert_user, result_text, seed_service, seed_user_secret,
    tool, tool_call, turn_ctx, NoopSink, RecordingSink, SeedService,
};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::capability::health::{system_clock, CapabilityHealth};
use kubeclaw_coordinator::capability::ErrorClass;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::secrets::resolve::{ServiceContext, TurnOrigin};
use kubeclaw_coordinator::turn::hooks::MAX_INLINE_CONTENT_BYTES;
use kubeclaw_coordinator::turn::TurnKind;
use kubeclaw_coordinator::turn::{run_turn, TurnDeps};
use kubeclaw_coordinator::{CallResult, FakeCapability, HttpMcpClient};
use kubeclaw_store::registry::{put_capability, CapabilityManifest};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const BROKER: &str = "http://broker.test:8443";
const CHAN: &str = "chan-a";
const CAP: &str = "gh";
const TMPL: &str = "github";

/// An MCP server: `initialize`, `tools/list` (one tool `lookup`), `tools/call` -> `reply`; notifications get 202.
struct Mcp {
    reply: String,
}
impl Respond for Mcp {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
        let method = body["method"].as_str().unwrap_or("");
        if method.starts_with("notifications/") {
            return ResponseTemplate::new(202);
        }
        let result = match method {
            "tools/list" => {
                json!({"tools": [{"name": "lookup", "description": "d", "inputSchema": {"type": "object"}}]})
            }
            "tools/call" => {
                json!({"content": [{"type": "text", "text": self.reply}], "isError": false})
            }
            _ => json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
        };
        ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
    }
}

async fn mcp_server(reply: &str) -> MockServer {
    let s = MockServer::start().await;
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(Mcp {
            reply: reply.to_string(),
        })
        .mount(&s)
        .await;
    s
}

async fn requests(server: &MockServer, method: &str) -> Vec<Request> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| {
            serde_json::from_slice::<Value>(&r.body)
                .map(|b| b["method"] == method)
                .unwrap_or(false)
        })
        .collect()
}

fn manifest(endpoint: &str, user_credentials: &[&str]) -> CapabilityManifest {
    CapabilityManifest {
        upstream: None,
        tools: None,
        approval_tools: Vec::new(),
        parallel_tools: Vec::new(),
        name: CAP.to_string(),
        image: format!("registry.example/{CAP}@sha256:{}", "0".repeat(64)),
        endpoint: endpoint.to_string(),
        credentials: vec![],
        user_credentials: user_credentials.iter().map(|s| s.to_string()).collect(),
        hooks: vec![],
        hook_config: Default::default(),
        uses: Default::default(),
        identity_claims: None,
        workload: None,
        tool_timeouts: Default::default(),
    }
}

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    tmpl: Uuid,
}

/// `alice` with a keyed per_user template `github`, `capability:gh` and `credential:github` granted (both halves).
async fn world(endpoint: &str, declared: &[&str], keyed: bool, grant_credential: bool) -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    let tmpl = Uuid::new_v4();
    seed_service(
        &pool,
        &SeedService {
            id: tmpl,
            name: TMPL,
            owner: None,
            scope: "per_user",
            status: "active",
            shared_secret: None,
        },
    )
    .await;
    if keyed {
        seed_user_secret(&pool, alice.0, &tmpl.to_string()).await;
    }
    put_capability(&pool, &manifest(endpoint, declared))
        .await
        .unwrap();
    grant_both(&pool, &alice, CHAN, "capability:gh").await;
    if grant_credential {
        grant_both(&pool, &alice, CHAN, "credential:github").await;
    }
    World {
        pool,
        _g: g,
        alice,
        tmpl,
    }
}

struct Turn {
    deps: TurnDeps,
    llm: Arc<FakeLlm>,
    sink: Arc<RecordingSink>,
}

fn turn(w: &World, caps: Arc<dyn kubeclaw_coordinator::CapabilityClient>) -> Turn {
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "gh__lookup", json!({})),
        done(),
    ]));
    let sink = Arc::new(RecordingSink::default());
    let mut deps = common::rich_deps(w.pool.clone(), llm.clone(), caps, sink.clone());
    deps.services = Arc::new(ServiceContext {
        broker_base_url: BROKER.to_string(),
        ..Default::default()
    });
    Turn { deps, llm, sink }
}

async fn run(t: &Turn, w: &World, direct: bool) -> String {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, "thread-1").await;
    if direct {
        ctx.origin = TurnOrigin::direct();
    }
    let turn_id = ctx.turn_id.0.clone();
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        run_turn(&t.deps, ctx, Some("go".into()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn itself must not error");
    turn_id
}

/// The typed failure codes the turn's End carried.
fn failure_codes(t: &Turn) -> Vec<String> {
    t.sink.last_end().rich.tool_failures.iter().map(|f| f.code.clone()).collect()
}

fn tool_text(t: &Turn) -> String {
    result_text(&t.llm.requests()[1], "c1")
}

#[tokio::test]
async fn a_direct_keyed_turn_sends_a_verifying_120s_token_and_the_service_urls() {
    let server = mcp_server("looked up").await;
    let w = world(&server.uri(), &[TMPL], true, true).await;
    let t = turn(
        &w,
        Arc::new(HttpMcpClient::new(std::time::Duration::from_secs(5))),
    );
    let turn_id = run(&t, &w, true).await;

    let calls = requests(&server, "tools/call").await;
    assert_eq!(calls.len(), 1);
    let token = calls[0]
        .headers
        .get("x-kubeclaw-user-credentials")
        .expect("the header")
        .to_str()
        .unwrap()
        .to_string();
    let body: Value = serde_json::from_slice(&calls[0].body).unwrap();
    assert_eq!(
        body["params"]["_meta"]["kubeclaw/user_services"],
        json!({ TMPL: format!("{BROKER}/s/{}", w.tmpl) })
    );
    let ring: &KeyRing = t.deps.keyring.as_ref().unwrap();
    let c = ring
        .verify(&token)
        .expect("verifies with the coordinator keyring");
    assert_eq!(
        (c.pri.as_str(), c.sub.as_str()),
        (
            w.alice.0.to_string().as_str(),
            w.alice.0.to_string().as_str()
        )
    );
    assert_eq!(c.tid, turn_id);
    assert_eq!(c.workload, "capability:gh");
    assert!(c.creds.is_empty());
    assert_eq!(c.svc.len(), 1);
    assert_eq!(
        (c.svc[0].id, c.svc[0].owner, c.svc[0].template),
        (w.tmpl, Some(w.alice.0), true)
    );
    let now = chrono::Utc::now().timestamp();
    assert!(
        c.exp - now <= 120 && c.exp - now > 100,
        "exp - now = {}",
        c.exp - now
    );
    assert_eq!(c.svc_exp, c.exp);
    assert_eq!(tool_text(&t), "looked up");
}

#[tokio::test]
async fn tools_list_and_initialize_never_carry_the_header() {
    let server = mcp_server("ok").await;
    let w = world(&server.uri(), &[TMPL], true, true).await;
    let t = turn(
        &w,
        Arc::new(HttpMcpClient::new(std::time::Duration::from_secs(5))),
    );
    run(&t, &w, true).await;
    let mut methods = vec![];
    for r in server.received_requests().await.unwrap() {
        let b: Value = serde_json::from_slice(&r.body).unwrap_or_default();
        let m = b["method"].as_str().unwrap_or("(delete)").to_string();
        if m != "tools/call" {
            assert!(
                r.headers.get("x-kubeclaw-user-credentials").is_none(),
                "{m}"
            );
            assert!(
                b["params"]["_meta"].get("kubeclaw/user_services").is_none(),
                "{m}"
            );
        }
        methods.push(m);
    }
    assert!(methods.iter().any(|m| m == "tools/list") && methods.iter().any(|m| m == "initialize"));
}

#[tokio::test]
async fn a_group_turn_never_reaches_the_capability_and_the_model_sees_needs_a_direct_conversation()
{
    let server = mcp_server("never").await;
    let w = world(&server.uri(), &[TMPL], true, true).await;
    let t = turn(
        &w,
        Arc::new(HttpMcpClient::new(std::time::Duration::from_secs(5))),
    );
    run(&t, &w, false).await;
    assert!(
        requests(&server, "tools/call").await.is_empty(),
        "no request reaches the server"
    );
    assert_eq!(tool_text(&t), "github needs a direct conversation");
    assert_eq!(failure_codes(&t), ["credential_required"]);
}

#[tokio::test]
async fn a_user_who_has_not_keyed_gets_the_secret_message_and_no_request() {
    let server = mcp_server("never").await;
    let w = world(&server.uri(), &[TMPL], false, true).await;
    let t = turn(
        &w,
        Arc::new(HttpMcpClient::new(std::time::Duration::from_secs(5))),
    );
    run(&t, &w, true).await;
    assert!(requests(&server, "tools/call").await.is_empty());
    assert_eq!(
        tool_text(&t),
        "This needs your key for github \u{2014} in a direct message send `/secret github`"
    );
    assert_eq!(failure_codes(&t), ["credential_required"]);
}

#[tokio::test]
async fn a_d0_deny_audits_and_sends_nothing() {
    let server = mcp_server("never").await;
    let w = world(&server.uri(), &[TMPL], true, false).await; // credential:github NOT granted
    let t = turn(
        &w,
        Arc::new(HttpMcpClient::new(std::time::Duration::from_secs(5))),
    );
    run(&t, &w, true).await;
    assert!(requests(&server, "tools/call").await.is_empty());
    assert_eq!(tool_text(&t), "capability tool gh__lookup is not permitted to use credential(s) github for this principal");
    assert_eq!(failure_codes(&t), ["not_permitted"], "capability D0 deny");
    let denied: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'credential:github' AND verdict = 'deny'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        denied, 1,
        "a refused call still leaves one audit row per name checked"
    );
}

#[tokio::test]
async fn a_capability_without_user_credentials_sends_no_header_and_no_meta_key() {
    let server = mcp_server("plain").await;
    let w = world(&server.uri(), &[], false, false).await;
    let t = turn(
        &w,
        Arc::new(HttpMcpClient::new(std::time::Duration::from_secs(5))),
    );
    run(&t, &w, true).await;
    let calls = requests(&server, "tools/call").await;
    assert_eq!(calls.len(), 1);
    assert!(calls[0]
        .headers
        .get("x-kubeclaw-user-credentials")
        .is_none());
    let body: Value = serde_json::from_slice(&calls[0].body).unwrap();
    assert!(body["params"]["_meta"]
        .get("kubeclaw/user_services")
        .is_none());
    assert_eq!(tool_text(&t), "plain");
    assert!(failure_codes(&t).is_empty(), "positive control: a plain capability call records no failure");
}

#[tokio::test]
async fn no_broker_origin_refuses_with_not_available_and_mints_nothing() {
    let server = mcp_server("never").await;
    let w = world(&server.uri(), &[TMPL], true, true).await;
    let mut t = turn(
        &w,
        Arc::new(HttpMcpClient::new(std::time::Duration::from_secs(5))),
    );
    t.deps.services = Arc::new(ServiceContext::default()); // broker_base_url == ""
    run(&t, &w, true).await;
    assert!(requests(&server, "tools/call").await.is_empty());
    assert_eq!(tool_text(&t), "github is not available");
    assert_eq!(failure_codes(&t), ["credential_required"], "no broker origin");
}

#[tokio::test]
async fn duplicate_declared_names_are_resolved_and_audited_once() {
    let server = mcp_server("looked up").await;
    let w = world(&server.uri(), &[TMPL, TMPL], true, true).await;
    let t = turn(
        &w,
        Arc::new(HttpMcpClient::new(std::time::Duration::from_secs(5))),
    );
    run(&t, &w, true).await;
    let calls = requests(&server, "tools/call").await;
    let body: Value = serde_json::from_slice(&calls[0].body).unwrap();
    assert_eq!(
        body["params"]["_meta"]["kubeclaw/user_services"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'credential:github'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn a_broker_secret_missing_body_from_the_capability_gains_the_secret_hint() {
    let reply = r#"upstream returned 424: {"error":"secret missing","code":"secret_missing"}"#;
    let server = MockServer::start().await;
    // isError result carrying the broker refusal text
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(move |req: &Request| {
            let b: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let m = b["method"].as_str().unwrap_or("");
            if m.starts_with("notifications/") {
                return ResponseTemplate::new(202);
            }
            let result = match m {
                "tools/list" => json!({"tools": [{"name": "lookup", "description": "d", "inputSchema": {"type": "object"}}]}),
                "tools/call" => json!({"content": [{"type": "text", "text": reply}], "isError": true}),
                _ => json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
            };
            ResponseTemplate::new(200).set_body_json(json!({"jsonrpc": "2.0", "id": b["id"], "result": result}))
        })
        .mount(&server)
        .await;
    let w = world(&server.uri(), &[TMPL], true, true).await;
    let t = turn(
        &w,
        Arc::new(HttpMcpClient::new(std::time::Duration::from_secs(5))),
    );
    run(&t, &w, true).await;
    assert!(
        tool_text(&t).contains("/secret github"),
        "{}",
        tool_text(&t)
    );
    assert_eq!(failure_codes(&t), ["credential_required"], "the broker secret_missing hint");
}

/// Review Focus 1. A fake whose every CALL fails before the capability answers: a call that reaches the client advances the
/// health state; a user-specific refusal returns before `record_outcome`, so it must not.
#[tokio::test]
async fn a_refused_user_credential_call_never_advances_capability_health() {
    async fn failures(
        declared: &[&str],
        direct: bool,
        keyed: bool,
        grant: bool,
        broker: bool,
    ) -> Option<u32> {
        let w = world("http://fake.test/mcp", declared, keyed, grant).await;
        let fake = FakeCapability::new(
            vec![tool("lookup")],
            HashMap::from([(
                "lookup".to_string(),
                CallResult {
                    content: json!([]),
                    is_error: false, structured_content: None,
                },
            )]),
        );
        fake.set_call_error(Some((ErrorClass::Connection, None)));
        let mut t = turn(&w, Arc::new(fake));
        t.deps.health = CapabilityHealth::in_memory(system_clock());
        if !broker {
            t.deps.services = Arc::new(ServiceContext::default());
        }
        for _ in 0..3 {
            t.llm = Arc::new(FakeLlm::scripted(vec![
                tool_call("c1", "gh__lookup", json!({})),
                done(),
            ]));
            t.deps.llm = t.llm.clone();
            run(&t, &w, direct).await;
        }
        t.deps.health.snapshot(CAP).map(|s| s.consecutive_failures)
    }
    // Control: no user_credentials, the call reaches the failing client three times.
    assert!(
        failures(&[], true, true, true, true).await.unwrap_or(0) >= 1,
        "control: a real failing call advances health"
    );
    // Refusals: group turn, not keyed. The client is never called.
    assert_eq!(
        failures(&[TMPL], false, true, true, true)
            .await
            .unwrap_or(0),
        0,
        "group turn"
    );
    assert_eq!(
        failures(&[TMPL], true, false, true, true)
            .await
            .unwrap_or(0),
        0,
        "not keyed"
    );
    assert_eq!(
        failures(&[TMPL], true, true, false, true)
            .await
            .unwrap_or(0),
        0,
        "D0 deny"
    );
    assert_eq!(
        failures(&[TMPL], true, true, true, false)
            .await
            .unwrap_or(0),
        0,
        "no broker origin"
    );
}

#[tokio::test]
async fn the_fake_records_the_token_the_arm_minted() {
    let w = world("http://fake.test/mcp", &[TMPL], true, true).await;
    let fake = Arc::new(FakeCapability::new(
        vec![tool("lookup")],
        HashMap::from([(
            "lookup".to_string(),
            CallResult {
                content: json!([]),
                is_error: false, structured_content: None,
            },
        )]),
    ));
    let t = turn(&w, fake.clone());
    run(&t, &w, true).await;
    let toks = fake.user_credential_tokens_for_tests();
    assert_eq!(toks.len(), 1);
    assert!(toks[0].1.is_some(), "the arm minted and passed a token");
    assert_eq!(fake.contexts()[0].1.user_services.len(), 1);
}

// ---------- on_turn_pre carries the credentials (hook-extensions spec 4.5) ----------

const GH_EP: &str = "http://gh.test/mcp";

fn hook_cap() -> Arc<FakeCapability> {
    let ok = |t: &str| CallResult {
        content: json!([{"type": "text", "text": t}]),
        is_error: false, structured_content: None,
    };
    let empty = || CallResult {
        content: json!([]),
        is_error: false, structured_content: None,
    };
    Arc::new(FakeCapability::new(
        vec![tool("lookup")],
        HashMap::from([
            ("lookup".to_string(), ok("looked up")),
            ("kubeclaw.on_turn_pre".to_string(), empty()),
            ("kubeclaw.on_turn_post".to_string(), empty()),
            ("kubeclaw.on_tool_result".to_string(), empty()),
        ]),
    ))
}
async fn declare_hooks(w: &World, hooks: &[&str], hook_config: serde_json::Value) {
    sqlx::query("UPDATE capability_manifest SET hooks = $1, hook_config = $2 WHERE name = 'gh'")
        .bind(hooks)
        .bind(hook_config)
        .execute(&w.pool)
        .await
        .unwrap();
}
async fn hook_turn(
    w: &World,
    cap: &Arc<FakeCapability>,
    script: Vec<Vec<kubeclaw_coordinator::llm::StreamEvent>>,
    direct: bool,
    kind: TurnKind,
    msg: &str,
) -> Turn {
    let llm = Arc::new(FakeLlm::scripted(script));
    let mut deps = common::rich_deps(w.pool.clone(), llm.clone(), cap.clone(), Arc::new(NoopSink));
    deps.services = Arc::new(ServiceContext {
        broker_base_url: BROKER.to_string(),
        ..Default::default()
    });
    let t = Turn { deps, llm, sink: Arc::new(RecordingSink::default()) };
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, "thread-1").await;
    ctx.kind = kind;
    if direct {
        ctx.origin = TurnOrigin::direct();
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        run_turn(&t.deps, ctx, Some(msg.into()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn itself must not error");
    t
}
fn calls_of(
    cap: &FakeCapability,
    tool: &str,
) -> Vec<kubeclaw_coordinator::capability::CallContext> {
    cap.contexts()
        .into_iter()
        .filter(|(t, _)| t == tool)
        .map(|(_, c)| c)
        .collect()
}
fn token_of(cap: &FakeCapability, tool: &str) -> Vec<Option<String>> {
    cap.user_credential_tokens_for_tests()
        .into_iter()
        .filter(|(t, _)| t == tool)
        .map(|(_, tok)| tok)
        .collect()
}
async fn credential_audits(w: &World, verdict: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = 'credential:github' AND verdict = $1",
    )
    .bind(verdict)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_direct_keyed_on_turn_pre_gets_the_header_and_user_services_and_no_other_hook_does() {
    let log = common::shared_log_buf();
    let w = world(GH_EP, &[TMPL], true, true).await;
    declare_hooks(
        &w,
        &[
            "kubeclaw.on_turn_pre",
            "kubeclaw.on_turn_post",
            "kubeclaw.on_tool_result",
        ],
        json!({}),
    )
    .await;
    let cap = hook_cap();
    let script = vec![
        common::tool_call("c1", "gh__lookup", json!({})),
        common::done(),
    ];
    let t = hook_turn(&w, &cap, script, true, TurnKind::Inbound, "go").await;

    // the on_turn_pre call: header present, verifying, and the meta lists exactly what the token includes
    let pre_ctx = calls_of(&cap, "kubeclaw.on_turn_pre");
    assert_eq!(pre_ctx.len(), 1);
    assert_eq!(
        pre_ctx[0].user_services,
        std::collections::BTreeMap::from([(TMPL.to_string(), format!("{BROKER}/s/{}", w.tmpl))])
    );
    let token = token_of(&cap, "kubeclaw.on_turn_pre")
        .remove(0)
        .expect("the header on on_turn_pre");
    let ring: &KeyRing = t.deps.keyring.as_ref().unwrap();
    let c = ring
        .verify(&token)
        .expect("verifies with the coordinator keyring");
    assert_eq!((c.workload.as_str(), c.svc.len()), ("capability:gh", 1));
    assert_eq!((c.svc[0].id, c.svc[0].owner), (w.tmpl, Some(w.alice.0)));
    let now = chrono::Utc::now().timestamp();
    assert!(
        c.exp - now <= 120 && c.exp - now > 100,
        "USER_CREDENTIAL_TTL: {}",
        c.exp - now
    );
    // on_turn_post and on_tool_result never carry it
    for hook in ["kubeclaw.on_turn_post", "kubeclaw.on_tool_result"] {
        assert!(
            !calls_of(&cap, hook).is_empty(),
            "positive control: {hook} ran"
        );
        assert!(
            token_of(&cap, hook).iter().all(Option::is_none),
            "{hook} carried a token"
        );
        assert!(
            calls_of(&cap, hook)
                .iter()
                .all(|c| c.user_services.is_empty()),
            "{hook} carried user_services"
        );
    }
    // the token is in no log line at info level or above
    let logs = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(
        logs.contains("turn finished"),
        "positive control: log lines are captured"
    );
    assert!(
        !logs.contains(&token),
        "the credential token never reaches the logs"
    );
}

#[tokio::test]
async fn one_d0_audit_round_per_capability_per_turn_and_duplicates_are_audited_once() {
    // a turn with ONLY the on_turn_pre hook (no tool call): exactly one credential decision for the name
    let w = world(GH_EP, &[TMPL, TMPL], true, true).await;
    declare_hooks(&w, &["kubeclaw.on_turn_pre"], json!({})).await;
    let cap = hook_cap();
    hook_turn(
        &w,
        &cap,
        vec![common::done()],
        true,
        TurnKind::Inbound,
        "go",
    )
    .await;
    assert_eq!(
        credential_audits(&w, "allow").await,
        1,
        "a duplicated declaration does not double-audit"
    );
    assert_eq!(calls_of(&cap, "kubeclaw.on_turn_pre").len(), 1);
}

#[tokio::test]
async fn a_scheduled_turn_an_unkeyed_user_and_a_d0_denial_call_the_hook_without_header_or_meta_and_the_turn_proceeds(
) {
    for (label, keyed, grant, direct, kind) in [
        ("scheduled", true, true, false, TurnKind::Scheduled),
        ("group (not direct)", true, true, false, TurnKind::Inbound),
        ("unkeyed", false, true, true, TurnKind::Inbound),
        ("d0 denied", true, false, true, TurnKind::Inbound),
    ] {
        let w = world(GH_EP, &[TMPL], keyed, grant).await;
        declare_hooks(&w, &["kubeclaw.on_turn_pre"], json!({})).await;
        let cap = hook_cap();
        let t = hook_turn(&w, &cap, vec![common::done()], direct, kind, "go").await;
        assert_eq!(
            calls_of(&cap, "kubeclaw.on_turn_pre").len(),
            1,
            "{label}: the hook still ran"
        );
        assert!(
            token_of(&cap, "kubeclaw.on_turn_pre")
                .iter()
                .all(Option::is_none),
            "{label}: no header"
        );
        assert!(
            calls_of(&cap, "kubeclaw.on_turn_pre")[0]
                .user_services
                .is_empty(),
            "{label}: no user_services"
        );
        assert_eq!(
            t.llm.requests().len(),
            1,
            "{label}: the turn proceeded to the model"
        );
        if !direct {
            assert_eq!(
                credential_audits(&w, "allow").await + credential_audits(&w, "deny").await,
                0,
                "{label}: not direct, no query and no audit row"
            );
        }
        if label == "d0 denied" {
            assert_eq!(credential_audits(&w, "deny").await, 1);
        }
    }
}

#[tokio::test]
async fn a_skipped_on_turn_pre_row_mints_nothing_and_audits_nothing() {
    // the payload is over the inline ceiling (include_text + a huge message), so the open row is skipped before any credential step
    let w = world(GH_EP, &[TMPL], true, true).await;
    declare_hooks(
        &w,
        &["kubeclaw.on_turn_pre"],
        json!({"kubeclaw.on_turn_pre": {"include_text": true}}),
    )
    .await;
    let cap = hook_cap();
    let big = "x".repeat(MAX_INLINE_CONTENT_BYTES + 1);
    hook_turn(
        &w,
        &cap,
        vec![common::done()],
        true,
        TurnKind::Inbound,
        &big,
    )
    .await;
    assert!(
        calls_of(&cap, "kubeclaw.on_turn_pre").is_empty(),
        "the oversize row was never called"
    );
    assert_eq!(
        credential_audits(&w, "allow").await + credential_audits(&w, "deny").await,
        0,
        "no D0 for a row that is never called"
    );
}

// ---------- negative coverage (fix round 1) ----------

#[tokio::test]
async fn on_turn_pre_of_a_capability_that_declares_no_user_credentials_gets_nothing_and_audits_nothing(
) {
    let w = world(GH_EP, &[], true, true).await;
    declare_hooks(&w, &["kubeclaw.on_turn_pre"], json!({})).await;
    let cap = hook_cap();
    hook_turn(
        &w,
        &cap,
        vec![common::done()],
        true,
        TurnKind::Inbound,
        "go",
    )
    .await;
    let ctxs = calls_of(&cap, "kubeclaw.on_turn_pre");
    assert_eq!(
        ctxs.len(),
        1,
        "positive control: the hook ran on a direct turn"
    );
    assert!(
        token_of(&cap, "kubeclaw.on_turn_pre")
            .iter()
            .all(Option::is_none),
        "no header"
    );
    assert!(ctxs[0].user_services.is_empty(), "no user_services");
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'credential:%'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(rows, 0, "no D0 / mint audit row");
}

#[tokio::test]
async fn on_turn_reply_of_a_user_credentials_capability_gets_no_header_on_a_direct_turn() {
    let w = world(GH_EP, &[TMPL], true, true).await;
    declare_hooks(
        &w,
        &["kubeclaw.on_turn_pre", "kubeclaw.on_turn_reply"],
        json!({}),
    )
    .await;
    let ok = || CallResult {
        content: json!([]),
        is_error: false, structured_content: None,
    };
    let cap = Arc::new(FakeCapability::new(
        vec![tool("lookup")],
        HashMap::from([
            ("kubeclaw.on_turn_pre".to_string(), ok()),
            ("kubeclaw.on_turn_reply".to_string(), ok()),
        ]),
    ));
    hook_turn(
        &w,
        &cap,
        vec![common::done()],
        true,
        TurnKind::Inbound,
        "go",
    )
    .await;
    assert!(
        token_of(&cap, "kubeclaw.on_turn_pre")[0].is_some(),
        "positive control: on_turn_pre carried it"
    );
    let reply = calls_of(&cap, "kubeclaw.on_turn_reply");
    assert_eq!(reply.len(), 1, "positive control: on_turn_reply ran");
    assert!(
        token_of(&cap, "kubeclaw.on_turn_reply")
            .iter()
            .all(Option::is_none),
        "no header"
    );
    assert!(reply[0].user_services.is_empty(), "no user_services");
}

/// Wire level: the real HTTP request an `on_turn_pre` carries the header and meta; `on_turn_reply` and `on_turn_post` do not.
// on_attachment is not driven here: it needs a decoded attachment through the workspace/rich-content path, which this keyed-user
// harness does not set up; its gate is the same `kind == OnTurnPre` test as on_turn_reply's.
#[tokio::test]
async fn on_the_wire_only_on_turn_pre_carries_the_header_and_the_meta_key() {
    let server = mcp_server("hooked").await;
    let w = world(&server.uri(), &[TMPL], true, true).await;
    let mut m = manifest(&server.uri(), &[TMPL]);
    m.hooks = vec![
        "kubeclaw.on_turn_pre".to_string(),
        "kubeclaw.on_turn_reply".to_string(),
        "kubeclaw.on_turn_post".to_string(),
    ];
    put_capability(&w.pool, &m).await.unwrap();
    let mut t = turn(
        &w,
        Arc::new(HttpMcpClient::new(std::time::Duration::from_secs(5))),
    );
    t.llm = Arc::new(FakeLlm::scripted(vec![done()]));
    t.deps.llm = t.llm.clone();
    run(&t, &w, true).await;
    let mut seen = HashMap::new();
    for r in requests(&server, "tools/call").await {
        let body: Value = serde_json::from_slice(&r.body).unwrap();
        let name = body["params"]["name"].as_str().unwrap().to_string();
        let has_header = r.headers.get("x-kubeclaw-user-credentials").is_some();
        let has_meta = body["params"]["_meta"]
            .get("kubeclaw/user_services")
            .is_some();
        seen.insert(name, (has_header, has_meta));
    }
    assert_eq!(
        seen.get("kubeclaw.on_turn_pre"),
        Some(&(true, true)),
        "{seen:?}"
    );
    for hook in ["kubeclaw.on_turn_reply", "kubeclaw.on_turn_post"] {
        assert_eq!(seen.get(hook), Some(&(false, false)), "{hook}: {seen:?}");
    }
}
