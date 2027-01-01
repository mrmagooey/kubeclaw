//! `kubeclaw/sandbox_exec` in the turn loop (docs/specs/2026-11-26-v2-sandbox-exec.md S2-S4, S10, S12-S19): offered only when switched on,
//! granted per sandbox, with an approval reachable and (for `none`) the network policy present; argv resolution and every refusal before a
//! Job; the per-call approval gate; the guard rule; the dispatch-time re-check; subagent runs; the metric. Real `run_turn`, real Postgres,
//! `FakeJobRunner` (canned results keyed by the synthetic row name `sandbox-<name>`).
//!
//! The `kubeclaw_sandbox_exec_total` counters are process-global: every test names its sandboxes uniquely.

mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::{done, grant_both, insert_channel, insert_user, result_block, result_text, rich_deps, shared_log_buf, turn_ctx};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent};
use kubeclaw_coordinator::task::agent_pass;
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::turn::agent::SYSTEM_PREFIX;
use kubeclaw_coordinator::turn::approval::Decision;
use kubeclaw_coordinator::turn::control::{Admission, Entered, Owner, SlotKey, TurnControl};
use kubeclaw_coordinator::turn::sandbox::{exec_total, SANDBOX_EXEC_TOOL, SANDBOX_NONE_AVAILABLE, SANDBOX_NO_USER, SANDBOX_SWITCHED_OFF};
use kubeclaw_coordinator::turn::{OutboundRich, TurnKind};
use kubeclaw_coordinator::{run_turn, FakeCapability, OutboundSink, RouteOutcome, TurnDeps};
use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile};
use kubeclaw_store::sandbox::SandboxManifest;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;

const CHAN: &str = "chan-1";
const NATIVE: &str = "alice-native";
const HANG: Duration = Duration::from_secs(30);
const CALL_HOOK: &str = "kubeclaw.on_tool_call";
const GUARD_URL: &str = "http://ga.test/mcp";
const START: &str = "kubeclaw/start_agent";
const IMAGE: &str = "registry.example/box@sha256:0000000000000000000000000000000000000000000000000000000000000000";

// ---------- harness ----------

/// Records every ephemeral reply: the text approval prompt rides `send_ephemeral_reply`.
#[derive(Default)]
struct Sink {
    prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl OutboundSink for Sink {
    fn bind_turn(&self, _t: &str, _i: &str) {}
    async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(&self, _t: &str, _text: &str, _e: Option<String>, _r: OutboundRich) -> anyhow::Result<RouteOutcome> {
        Ok(RouteOutcome::Delivered)
    }
    async fn send_ephemeral_reply(&self, _running: &str, _fresh: &str, _conv: &str, text: &str) -> RouteOutcome {
        self.prompts.lock().unwrap().push(text.to_string());
        RouteOutcome::Delivered
    }
}

/// One registered sandbox of a test.
struct Sb {
    name: String,
    network: &'static str,
    approval: &'static str,
    commands: Value,
    granted: bool,
    canned: Option<JobResult>,
}

fn allow(items: &[&str]) -> Value {
    json!({"mode": "allowlist", "allow": items})
}

fn any() -> Value {
    json!({"mode": "any"})
}

/// A `network: none` sandbox, granted to alice.
fn sb(name: &str, approval: &'static str, commands: Value) -> Sb {
    Sb { name: name.to_string(), network: "none", approval, commands, granted: true, canned: None }
}

impl Sb {
    fn net(mut self, n: &'static str) -> Self {
        self.network = n;
        self
    }
    fn ungranted(mut self) -> Self {
        self.granted = false;
        self
    }
    fn canned(mut self, r: JobResult) -> Self {
        self.canned = Some(r);
        self
    }
}

fn manifest(s: &Sb) -> SandboxManifest {
    SandboxManifest {
        name: s.name.clone(),
        image: IMAGE.to_string(),
        description: format!("the {} sandbox", s.name),
        commands: s.commands.clone(),
        network: s.network.to_string(),
        credentials: vec![],
        runtime_class: None,
        limits: json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256}),
        approval: s.approval.to_string(),
        warm: None,
        run_as: None,
        volumes: vec![],
        export: true,
    }
}

fn exec_ok(text: &str) -> JobResult {
    JobResult::Ok(json!({
        "content": [{"type": "text", "text": text}],
        "isError": false,
        "_meta": {"kubeclaw/exec": {"exit_code": 0, "signal": null, "timed_out": false, "stdout_truncated": false, "duration_ms": 5}},
    }))
}

fn exec_nonzero() -> JobResult {
    JobResult::Ok(json!({
        "content": [{"type": "text", "text": "boom"}],
        "isError": true,
        "_meta": {"kubeclaw/exec": {"exit_code": 3, "signal": null, "timed_out": false, "stdout_truncated": false, "duration_ms": 5}},
    }))
}

/// What the first model request does to the world AFTER the turn listed its tools and BEFORE any call is admitted.
enum Action {
    NetworkDown,
    Delete(String),
    ChangeImage(String),
}

struct Flip {
    inner: Arc<FakeLlm>,
    jobs: Arc<FakeJobRunner>,
    pool: PgPool,
    action: Mutex<Option<Action>>,
}

#[async_trait]
impl LlmProvider for Flip {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let action = self.action.lock().unwrap().take();
        match action {
            Some(Action::NetworkDown) => self.jobs.set_sandbox_network_ready(false),
            Some(Action::Delete(name)) => {
                kubeclaw_store::sandbox::delete(&self.pool, &name).await?;
            }
            Some(Action::ChangeImage(name)) => {
                sqlx::query("UPDATE sandbox_manifest SET image = $2 WHERE name = $1")
                    .bind(name)
                    .bind(IMAGE.replace("box@", "other@"))
                    .execute(&self.pool)
                    .await?;
            }
            None => {}
        }
        self.inner.complete(req).await
    }
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    sink: Arc<Sink>,
    llm: Arc<FakeLlm>,
    flip: Arc<Flip>,
    jobs: Arc<FakeJobRunner>,
    deps: Arc<TurnDeps>,
}

#[derive(Default)]
struct Opts {
    /// `KUBECLAW_SANDBOX_EXEC` off.
    disabled: bool,
    /// Resources granted to alice besides the sandboxes' own.
    extra_grants: Vec<&'static str>,
    /// An `on_tool_call` guard that answers with this `_meta`.
    guard: Option<Value>,
    /// `KUBECLAW_APPROVAL_MAX_ARGS_BYTES`.
    max_args: Option<usize>,
    /// `KUBECLAW_EGRESS_TAG_GRACE_MS`.
    grace: Option<Duration>,
}

async fn world(script: Vec<Vec<StreamEvent>>, sandboxes: Vec<Sb>, opts: Opts) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    let mut canned = HashMap::new();
    for s in &sandboxes {
        kubeclaw_store::sandbox::put(&pool, &manifest(s)).await.unwrap();
        if s.granted {
            grant_both(&pool, &alice, CHAN, &format!("sandbox:{}", s.name)).await;
        }
        canned.insert(format!("sandbox-{}", s.name), s.canned.clone().unwrap_or_else(|| exec_ok("sandbox-out")));
    }
    for r in opts.extra_grants {
        grant_both(&pool, &alice, CHAN, r).await;
    }
    let mut cap = FakeCapability::new(vec![], HashMap::<String, CallResult>::new());
    if let Some(meta) = opts.guard {
        common::seed_capability(&pool, "ga", GUARD_URL, &[CALL_HOOK]).await;
        grant_both(&pool, &alice, CHAN, "capability:ga").await;
        cap = cap.with_endpoint_answer(GUARD_URL, CALL_HOOK, CallResult { content: json!([]), is_error: false, structured_content: None }, Some(meta));
    }
    let jobs = Arc::new(FakeJobRunner::new(canned));
    let sink = Arc::new(Sink::default());
    let llm = Arc::new(FakeLlm::scripted(script));
    let flip = Arc::new(Flip { inner: llm.clone(), jobs: jobs.clone(), pool: pool.clone(), action: Mutex::new(None) });
    let mut d = rich_deps(pool.clone(), flip.clone(), Arc::new(cap), sink.clone());
    d.jobs = jobs.clone();
    d.egress_tag_grace = opts.grace.unwrap_or_default();
    let mut control = TurnControl::default().with_sandbox_exec(!opts.disabled).with_approval_timeout(Duration::from_secs(60));
    if let Some(n) = opts.max_args {
        control = control.with_approval_max_args_bytes(n);
    }
    d.turn_control = Arc::new(control);
    W { pool, _g: g, alice, sink, llm, flip, jobs, deps: Arc::new(d) }
}

fn call(id: &str, args: Value) -> StreamEvent {
    StreamEvent::ToolCall { id: id.into(), name: SANDBOX_EXEC_TOOL.into(), arguments: args }
}

fn batch(calls: Vec<StreamEvent>) -> Vec<StreamEvent> {
    let mut v = calls;
    v.push(StreamEvent::End { stop_reason: "tool_use".into() });
    v
}

fn args(sandbox: &str, argv: Value) -> Value {
    json!({"sandbox": sandbox, "argv": argv})
}

/// One turn of `kind` that never waits for an approval.
async fn run_kind(w: &W, kind: TurnKind, conv: &str) {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.kind = kind;
    ctx.native_identity = Some(NATIVE.to_string());
    run_turn(&w.deps, ctx, Some("go".into()), Vec::new()).await.expect("run_turn");
}

async fn run(w: &W) {
    run_kind(w, TurnKind::Inbound, "c1").await;
}

struct Running {
    handle: tokio::task::JoinHandle<anyhow::Result<RouteOutcome>>,
}

/// Admits and spawns one inbound turn that can wait for an approval decision.
async fn spawn_turn(w: &W, conv: &str) -> Running {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.native_identity = Some(NATIVE.to_string());
    let turn_id = ctx.turn_id.0.clone();
    let slot = match w.deps.turn_control.enter(
        SlotKey::new(CHAN, conv),
        Admission { turn_id, owner: Owner::new(w.alice, NATIVE), idempotency_key: None },
    ) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    };
    let deps = w.deps.clone();
    let handle = tokio::spawn(async move {
        let _slot = slot;
        run_turn(&deps, ctx, Some("go".into()), Vec::new()).await
    });
    Running { handle }
}

/// Waits (bounded) for the `n`-th prompt and returns `(code, full text)`.
async fn prompt(w: &W, n: usize) -> (String, String) {
    tokio::time::timeout(HANG, async {
        loop {
            if let Some(text) = w.sink.prompts.lock().unwrap().get(n - 1) {
                let code = text.split("/approve ").nth(1).unwrap()[..6].to_string();
                return (code, text.clone());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("prompt {n} never arrived"))
}

async fn decide(w: &W, conv: &str, code: &str, d: Decision) {
    common::decide_code(&w.deps, &SlotKey::new(CHAN, conv), &Owner::new(w.alice, NATIVE), code, d).await.expect("decide");
}

async fn finish(r: Running) {
    tokio::time::timeout(HANG, r.handle).await.expect("turn hung").unwrap().expect("run_turn");
}

fn prompts(w: &W) -> usize {
    w.sink.prompts.lock().unwrap().len()
}

/// The sandbox tool of the turn's FIRST model request, if it was offered.
fn offered(w: &W, request: usize) -> Option<kubeclaw_coordinator::llm::ToolDef> {
    w.llm.requests()[request].tools.iter().find(|t| t.name == SANDBOX_EXEC_TOOL).cloned()
}

fn enum_of(t: &kubeclaw_coordinator::llm::ToolDef) -> Vec<String> {
    t.input_schema["properties"]["sandbox"]["enum"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect()
}

fn seen(w: &W, id: &str) -> (String, bool) {
    let req = w.llm.requests().last().unwrap().clone();
    (result_text(&req, id), result_block(&req, id)["is_error"].as_bool().unwrap_or(false))
}

// ---------- the offer ----------

#[tokio::test]
async fn offered_when_enabled_granted_with_an_approval_reachable_and_described_by_its_sandboxes() {
    let w = world(
        vec![done()],
        vec![sb("off_a", "always", allow(&["/bin/cat", "/usr/bin/jq"])), sb("off_b", "never", any()), sb("off_hidden", "always", any()).ungranted()],
        Opts::default(),
    )
    .await;
    run(&w).await;
    let t = offered(&w, 0).expect("the tool is offered");
    assert_eq!(enum_of(&t), ["off_a", "off_b"], "granted sandboxes only, in name order");
    let schema = &t.input_schema;
    assert_eq!(schema["required"], json!(["sandbox", "argv"]));
    assert_eq!(schema["properties"]["argv"]["minItems"], 1);
    assert_eq!(schema["properties"]["argv"]["maxItems"], 256);
    assert!(schema["properties"]["stdin"].is_object() && schema["properties"]["cwd"].is_object() && schema["properties"]["timeout_seconds"].is_object());
    assert!(t.description.contains("off_a") && t.description.contains("the off_a sandbox"), "{}", t.description);
    assert!(t.description.contains("/bin/cat, /usr/bin/jq"), "the allowed commands are listed: {}", t.description);
    assert!(t.description.contains("any program in the image (absolute paths)"), "{}", t.description);
    assert!(!t.description.contains("off_hidden"), "an ungranted sandbox is not described");
}

#[tokio::test]
async fn the_description_lists_at_most_twenty_commands_then_and_n_more() {
    let many: Vec<String> = (0..23).map(|i| format!("/bin/c{i:02}")).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let w = world(vec![done()], vec![sb("lim_a", "always", allow(&refs))], Opts::default()).await;
    run(&w).await;
    let d = offered(&w, 0).unwrap().description;
    assert!(d.contains("/bin/c19") && !d.contains("/bin/c20") && d.contains("and 3 more"), "{d}");
}

#[tokio::test]
async fn not_offered_when_the_switch_is_off() {
    let w = world(vec![done()], vec![sb("sw_a", "always", any())], Opts { disabled: true, ..Default::default() }).await;
    run(&w).await;
    assert!(offered(&w, 0).is_none());
}

/// A call to the sandbox tool on a turn that was not offered it is answered with why, never `unknown tool`, and never names a sandbox.
#[tokio::test]
async fn a_call_to_the_sandbox_tool_when_it_was_not_offered_says_why() {
    let not_offered = |reason: &str| (format!("{SANDBOX_EXEC_TOOL} is not offered on this turn: {reason}"), true);
    let script = || vec![batch(vec![call("c1", args("sw_a", json!(["/bin/true"])))]), done()];

    let w = world(script(), vec![sb("sw_a", "always", any())], Opts { disabled: true, ..Default::default() }).await;
    run(&w).await;
    assert_eq!(seen(&w, "c1"), not_offered(SANDBOX_SWITCHED_OFF));
    assert!(w.jobs.received().is_empty());

    let w = world(script(), vec![sb("sw_a", "always", any())], Opts::default()).await;
    run_kind(&w, TurnKind::Scheduled, "s1").await;
    assert_eq!(seen(&w, "c1"), not_offered(SANDBOX_NO_USER));
    assert!(w.jobs.received().is_empty());

    let w = world(script(), vec![sb("sw_a", "always", any()).ungranted()], Opts::default()).await;
    run(&w).await;
    let (text, is_error) = seen(&w, "c1");
    assert_eq!((text.clone(), is_error), not_offered(SANDBOX_NONE_AVAILABLE));
    assert!(!text.contains("sw_a") && !text.contains("sandbox:"), "{text}");
    assert!(w.jobs.received().is_empty());
}

#[tokio::test]
async fn not_offered_without_a_sandbox_grant_and_a_tool_grant_gives_none() {
    // `tool:*` and a literal `tool:` resource for the tool name never reach a `sandbox:` resource (S3).
    let w = world(
        vec![done()],
        vec![sb("grant_a", "always", any()).ungranted()],
        Opts { extra_grants: vec!["tool:*", "tool:kubeclaw/sandbox_exec", "capability:*"], ..Default::default() },
    )
    .await;
    run(&w).await;
    assert!(offered(&w, 0).is_none());
}

#[tokio::test]
async fn not_offered_where_no_approval_is_reachable() {
    let w = world(vec![done(), done(), done()], vec![sb("nou_a", "never", any())], Opts::default()).await;
    run_kind(&w, TurnKind::Scheduled, "s1").await;
    assert!(offered(&w, 0).is_none(), "a scheduled turn has no user, whatever the sandbox's approval mode");
    run_kind(&w, TurnKind::TaskResult, "s2").await;
    assert!(offered(&w, 1).is_none(), "nor a task-result turn");
    let mut capability_started = turn_ctx(&w.pool, w.alice, CHAN, "s3").await;
    capability_started.started_via = Some("capability:x".into());
    run_turn(&w.deps, capability_started, Some("go".into()), Vec::new()).await.unwrap();
    assert!(offered(&w, 2).is_none(), "nor a capability-started turn");
}

#[tokio::test]
async fn none_sandboxes_are_hidden_while_the_network_policy_is_missing() {
    let w = world(vec![done(), done()], vec![sb("net_none", "always", any()), sb("net_broker", "always", any()).net("broker")], Opts::default()).await;
    run(&w).await;
    assert_eq!(enum_of(&offered(&w, 0).unwrap()), ["net_broker", "net_none"]);
    w.jobs.set_sandbox_network_ready(false);
    run_kind(&w, TurnKind::Inbound, "c2").await;
    assert_eq!(enum_of(&offered(&w, 1).unwrap()), ["net_broker"], "a none sandbox is hidden, a broker one is not");

    let only_none = world(vec![done()], vec![sb("net_only", "always", any())], Opts::default()).await;
    only_none.jobs.set_sandbox_network_ready(false);
    run(&only_none).await;
    assert!(offered(&only_none, 0).is_none(), "no sandbox left: the tool is absent");
}

#[tokio::test]
async fn at_most_sixteen_sandboxes_are_offered_by_name_order_counting_only_granted_ones() {
    let all: Vec<Sb> = (1..=20).map(|i| sb(&format!("cap{i:02}"), "always", any())).collect();
    let w = world(vec![done()], all, Opts::default()).await;
    run(&w).await;
    let names = enum_of(&offered(&w, 0).unwrap());
    assert_eq!(names.len(), 16);
    assert_eq!((names[0].as_str(), names[15].as_str()), ("cap01", "cap16"));

    // A principal granted only later names still sees up to 16 of its own.
    let later: Vec<Sb> = (1..=20).map(|i| { let s = sb(&format!("lat{i:02}"), "always", any()); if i <= 2 { s.ungranted() } else { s } }).collect();
    let w = world(vec![done()], later, Opts::default()).await;
    run(&w).await;
    let names = enum_of(&offered(&w, 0).unwrap());
    assert_eq!((names.len(), names[0].as_str(), names[15].as_str()), (16, "lat03", "lat18"));
}

#[tokio::test]
async fn at_most_sixty_four_authorizations_are_checked_per_listing() {
    // 70 registered, only the 65th granted: the scan stops after 64 checks, so nothing is offered.
    let many = |granted: usize| -> Vec<Sb> {
        (1..=70).map(|i| { let s = sb(&format!("chk{i:02}"), "always", any()); if i == granted { s } else { s.ungranted() } }).collect()
    };
    let w = world(vec![done()], many(65), Opts::default()).await;
    run(&w).await;
    assert!(offered(&w, 0).is_none(), "the 65th sandbox is never checked");
    // The 64th is the last one checked.
    let w = world(vec![done()], many(64), Opts::default()).await;
    run(&w).await;
    assert_eq!(enum_of(&offered(&w, 0).unwrap()), ["chk64"]);
}

#[tokio::test]
async fn a_failing_sandbox_listing_leaves_the_turn_alone() {
    let w = world(vec![done()], vec![sb("brk_a", "always", any())], Opts::default()).await;
    sqlx::query("ALTER TABLE sandbox_manifest RENAME TO sandbox_manifest_broken").execute(&w.pool).await.unwrap();
    run(&w).await;
    assert!(offered(&w, 0).is_none(), "no sandbox tool when the listing fails");
    assert_eq!(w.llm.requests().len(), 1, "the turn still reached the model");
}

#[tokio::test]
async fn a_gated_call_too_large_to_show_says_how_to_fix_it() {
    let big = json!({"sandbox": "big_a", "argv": ["/bin/cat"], "stdin": "x".repeat(3000)});
    let w = world(vec![batch(vec![call("c1", big)]), done()], vec![sb("big_a", "always", any())], Opts { max_args: Some(1000), ..Default::default() }).await;
    run(&w).await;
    assert_eq!(prompts(&w), 0);
    assert_eq!(
        seen(&w, "c1"),
        ("this call is too large to show for approval (raise KUBECLAW_APPROVAL_MAX_ARGS_BYTES or send less stdin)".to_string(), true)
    );
    assert!(w.jobs.received().is_empty());
}

// ---------- argv resolution: nothing that is refused reaches the runner ----------

#[tokio::test]
async fn disallowed_ambiguous_relative_and_badly_placed_calls_never_reach_the_runner() {
    let calls = vec![
        call("denied", args("ref_allow", json!(["rm", "-rf", "/"]))),
        call("abs_denied", args("ref_allow", json!(["/bin/rm"]))),
        call("ambiguous", args("ref_allow", json!(["cat"]))),
        call("relative", args("ref_any", json!(["ls", "-l"]))),
        call("dot_relative", args("ref_any", json!(["./ls"]))),
        call("nul", args("ref_any", json!(["/bin/echo", "a\u{0}b"]))),
        call("cwd_escape", json!({"sandbox": "ref_any", "argv": ["/bin/ls"], "cwd": "/work/../etc"})),
        call("cwd_elsewhere", json!({"sandbox": "ref_any", "argv": ["/bin/ls"], "cwd": "/etc"})),
        call("cwd_relative", json!({"sandbox": "ref_any", "argv": ["/bin/ls"], "cwd": "sub"})),
        call("ok", json!({"sandbox": "ref_any", "argv": ["/bin/ls"], "cwd": "/tmp/x"})),
    ];
    let w = world(
        vec![batch(calls), done()],
        vec![sb("ref_allow", "never", allow(&["/bin/cat", "/usr/bin/cat", "/usr/bin/jq"])), sb("ref_any", "never", any())],
        Opts::default(),
    )
    .await;
    run(&w).await;

    let (denied, is_err) = seen(&w, "denied");
    assert!(is_err && denied.contains("not an allowed command") && denied.contains("/usr/bin/jq"), "{denied}");
    assert!(seen(&w, "abs_denied").0.contains("not an allowed command"));
    let (amb, _) = seen(&w, "ambiguous");
    assert!(amb.contains("matches several") && amb.contains("/bin/cat, /usr/bin/cat"), "{amb}");
    for id in ["relative", "dot_relative"] {
        assert_eq!(seen(&w, id).0, "use an absolute path; this sandbox has no PATH lookup", "{id}");
    }
    assert!(seen(&w, "nul").0.contains("NUL"));
    for id in ["cwd_escape", "cwd_elsewhere", "cwd_relative"] {
        let (t, e) = seen(&w, id);
        assert!(e && t.contains("cwd"), "{id}: {t}");
    }
    assert_eq!(seen(&w, "ok"), ("sandbox-out".to_string(), false));
    assert_eq!(w.jobs.fed_for("sandbox-ref_allow").len(), 0, "nothing allowlisted ran");
    let fed = w.jobs.fed_for("sandbox-ref_any");
    assert_eq!(fed.len(), 1, "only the positive control reached the runner: {fed:?}");
    assert_eq!(fed[0]["cwd"], "/tmp/x");
    assert_eq!(w.jobs.received().len(), 1);
}

#[tokio::test]
async fn an_unknown_sandbox_is_refused_before_any_authorization_of_a_tool() {
    let w = world(vec![batch(vec![call("c1", args("nope", json!(["/bin/ls"])))]), done()], vec![sb("unk_a", "never", any())], Opts::default()).await;
    run(&w).await;
    assert_eq!(seen(&w, "c1"), ("no such sandbox".to_string(), true));
    assert!(w.jobs.received().is_empty());
    let tool_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'tool:%sandbox%'").fetch_one(&w.pool).await.unwrap();
    assert_eq!(tool_rows, 0, "there is no `tool:` resource for the sandbox tool");
    let sandbox_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'sandbox:unk_a'").fetch_one(&w.pool).await.unwrap();
    assert!(sandbox_rows >= 1, "the listing authorized sandbox:unk_a");
}

// ---------- the gate ----------

#[tokio::test]
async fn approval_always_prompts_with_the_resolved_argv_and_runs_after_approve_with_the_spec_fed() {
    let log = shared_log_buf();
    let a = json!({"sandbox": "gate_a", "argv": ["jq", ".a"], "stdin": "{\"a\":1}"});
    let w = world(vec![batch(vec![call("c1", a)]), done()], vec![sb("gate_a", "always", allow(&["/bin/cat", "/usr/bin/jq"]))], Opts::default()).await;
    let r = spawn_turn(&w, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(w.jobs.fed_for("sandbox-gate_a").is_empty(), "nothing ran before the decision");
    assert!(text.contains("kubeclaw/sandbox_exec"), "{text}");
    assert!(text.contains("\"argv\":[\"/usr/bin/jq\",\".a\"]"), "the basename was resolved to the absolute path in what is shown: {text}");
    assert!(text.contains("\"stdin\":\"{\\\"a\\\":1}\"") && text.contains("\"cwd\":\"/work\"") && text.contains("\"timeout_seconds\":60"), "{text}");
    assert!(text.contains("\"settings\":{\"approval\":\"always\",\"commands\":{\"allow\":[\"/bin/cat\",\"/usr/bin/jq\"],\"mode\":\"allowlist\"},\"credentials\":[],\"image\":") && text.contains("\"network\":\"none\""), "{text}");
    assert!(text.contains("\"limits\":{\"cpu\":\"1\",\"memory\":\"512Mi\",\"output_max_bytes\":262144,\"timeout_seconds\":60,\"work_mib\":256}") && text.contains("\"run_as\":null"), "{text}");
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;

    let fed = w.jobs.fed_for("sandbox-gate_a");
    assert_eq!(fed.len(), 1);
    assert_eq!(
        fed[0],
        json!({"v": 1, "argv": ["/usr/bin/jq", ".a"], "stdin": "{\"a\":1}", "cwd": "/work", "timeout_ms": 54_000, "output_max_bytes": 262_144}),
        "the executor spec of cycle 1 from the resolved argv; E12 applied to the 60 s limit"
    );
    assert_eq!(seen(&w, "c1"), ("sandbox-out".to_string(), false));
    let logs = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    let lines: Vec<&str> = logs.lines().filter(|l| l.contains("exec tool") && l.contains("sandbox-gate_a")).collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    for want in ["argv0=/usr/bin/jq", "argv_len=2", "exit_code=0", "timed_out=false"] {
        assert!(lines[0].contains(want), "{want} missing from {}", lines[0]);
    }
    assert!(!logs.contains("{\\\"a\\\":1}") && !logs.contains(".a\""), "no argument value reaches the log");
    // The audit row of the call carries the sandbox resource.
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'sandbox:gate_a' AND verdict = 'allow'").fetch_one(&w.pool).await.unwrap();
    assert!(rows >= 2, "listing and the call each authorized sandbox:gate_a");
}

#[tokio::test]
async fn approval_never_runs_at_once() {
    let w = world(vec![batch(vec![call("c1", args("never_a", json!(["/bin/cat", "x"])))]), done()], vec![sb("never_a", "never", allow(&["/bin/cat"]))], Opts::default()).await;
    run(&w).await;
    assert_eq!(prompts(&w), 0, "no prompt");
    assert_eq!(w.jobs.fed_for("sandbox-never_a").len(), 1);
    assert_eq!(seen(&w, "c1"), ("sandbox-out".to_string(), false));
}

#[tokio::test]
async fn a_denied_call_does_not_suppress_the_next_prompt_but_the_same_call_is_not_asked_twice() {
    let calls = vec![
        call("c1", args("key_a", json!(["/bin/cat", "one"]))),
        call("c2", args("key_a", json!(["/bin/cat", "two"]))),
        call("c3", args("key_a", json!(["/bin/cat", "one"]))),
    ];
    let w = world(vec![batch(calls), done()], vec![sb("key_a", "always", allow(&["/bin/cat"]))], Opts::default()).await;
    let r = spawn_turn(&w, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains("\"one\""), "{text}");
    decide(&w, "c1", &code, Decision::Deny).await;
    // The other argv is asked again: the key is per call, not per tool.
    let (code, text) = prompt(&w, 2).await;
    assert!(text.contains("\"two\""), "{text}");
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(prompts(&w), 2, "the repeat of the denied call raised no third prompt");
    let fed = w.jobs.fed_for("sandbox-key_a");
    assert_eq!(fed.len(), 1);
    assert_eq!(fed[0]["argv"], json!(["/bin/cat", "two"]));
    let (denied, e1) = seen(&w, "c1");
    let (repeat, e3) = seen(&w, "c3");
    assert!(e1 && e3 && denied == repeat, "{denied} / {repeat}");
    assert_eq!(seen(&w, "c2"), ("sandbox-out".to_string(), false));
}

/// The `refused_by` label of the `tool.finished` of call `call` in alice's only activity entry.
fn refused_by_of(deps: &TurnDeps, alice: PrincipalId, call: &str) -> Option<kubeclaw_coordinator::activity::RefusedBy> {
    use kubeclaw_coordinator::activity::{access::Reader, EventBody};
    let hub = deps.turn_control.activity();
    let r = Reader { principal: alice, admin: false, members: Default::default() };
    let entry = hub.visible_summaries(&r, None, None).pop().expect("an activity entry");
    let view = hub.turn_view(&r, &entry.turn_id).expect("the entry");
    view.events
        .iter()
        .find_map(|e| match &e.body {
            EventBody::ToolFinished { call_id, refused_by, .. } if call_id == call => Some(*refused_by),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool.finished for {call}"))
}

#[tokio::test]
async fn a_guard_rewrite_that_changes_the_sandbox_is_refused_and_other_rewrites_are_not() {
    let rewrite = |a: Value| Some(json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": a}));
    let sandboxes = || vec![sb("gd_a", "never", any()), sb("gd_b", "never", any())];

    let w = world(
        vec![batch(vec![call("c1", args("gd_a", json!(["/bin/cat"])))]), done()],
        sandboxes(),
        Opts { guard: rewrite(args("gd_b", json!(["/bin/cat"]))), ..Default::default() },
    )
    .await;
    run(&w).await;
    assert_eq!(seen(&w, "c1"), ("a guard may not change the sandbox".to_string(), true));
    assert_eq!(
        refused_by_of(&w.deps, w.alice, "c1"),
        Some(kubeclaw_coordinator::activity::RefusedBy::Guard),
        "the activity entry labels the refusal as the guard's"
    );
    assert!(w.jobs.received().is_empty(), "no Job for either sandbox");

    let w = world(
        vec![batch(vec![call("c1", args("gd_a", json!(["/bin/cat"])))]), done()],
        sandboxes(),
        Opts { guard: rewrite(args("gd_a", json!(["/bin/cat", "rewritten"]))), ..Default::default() },
    )
    .await;
    run(&w).await;
    let fed = w.jobs.fed_for("sandbox-gd_a");
    assert_eq!(fed.len(), 1, "a rewrite inside the same sandbox runs");
    assert_eq!(fed[0]["argv"], json!(["/bin/cat", "rewritten"]));
}

// ---------- network readiness and the dispatch-time re-read ----------

#[tokio::test]
async fn a_none_sandbox_is_refused_when_the_policy_goes_missing_after_listing() {
    let w = world(
        vec![batch(vec![call("n1", args("rdy_none", json!(["/bin/ls"]))), call("n2", args("rdy_broker", json!(["/bin/ls"])))]), done()],
        vec![sb("rdy_none", "never", any()), sb("rdy_broker", "never", any()).net("broker")],
        Opts::default(),
    )
    .await;
    *w.flip.action.lock().unwrap() = Some(Action::NetworkDown);
    run(&w).await;
    assert_eq!(seen(&w, "n1"), ("the sandbox network policy is missing".to_string(), true));
    assert_eq!(seen(&w, "n2"), ("sandbox-out".to_string(), false), "a broker sandbox does not depend on the policy");
    assert!(w.jobs.fed_for("sandbox-rdy_none").is_empty());
}

#[tokio::test]
async fn a_sandbox_deleted_or_changed_after_listing_is_refused_at_dispatch() {
    let w = world(vec![batch(vec![call("c1", args("del_a", json!(["/bin/ls"])))]), done()], vec![sb("del_a", "never", any())], Opts::default()).await;
    *w.flip.action.lock().unwrap() = Some(Action::Delete("del_a".into()));
    run(&w).await;
    assert_eq!(seen(&w, "c1"), ("no such sandbox".to_string(), true));
    assert!(w.jobs.received().is_empty());

    let w = world(vec![batch(vec![call("c1", args("chg_a", json!(["/bin/ls"])))]), done()], vec![sb("chg_a", "never", any())], Opts::default()).await;
    *w.flip.action.lock().unwrap() = Some(Action::ChangeImage("chg_a".into()));
    run(&w).await;
    assert_eq!(seen(&w, "c1"), ("the sandbox changed; ask again".to_string(), true));
    assert!(w.jobs.received().is_empty());
    assert!(exec_total("chg_a", "refused") >= 1);
}

// ---------- the metric ----------

#[tokio::test]
async fn the_metric_counts_each_call_once_by_outcome() {
    let calls = vec![
        call("ok", args("met_ok", json!(["/bin/ls"]))),
        call("nz", args("met_nz", json!(["/bin/ls"]))),
        call("to", args("met_to", json!(["/bin/ls"]))),
        call("rf", args("met_ok", json!(["relative"]))),
        call("unk", args("met_missing", json!(["/bin/ls"]))),
        call("dn", args("met_ap", json!(["/bin/ls"]))),
    ];
    let w = world(
        vec![batch(calls), done()],
        vec![
            sb("met_ok", "never", any()),
            sb("met_nz", "never", any()).canned(exec_nonzero()),
            sb("met_to", "never", any()).canned(JobResult::Timeout),
            sb("met_ap", "always", any()),
        ],
        Opts::default(),
    )
    .await;
    let unknown_before = exec_total("unknown", "refused");
    let r = spawn_turn(&w, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    decide(&w, "c1", &code, Decision::Deny).await;
    finish(r).await;
    assert_eq!(exec_total("met_ok", "ok"), 1);
    assert_eq!(exec_total("met_nz", "nonzero"), 1);
    assert_eq!(exec_total("met_to", "timeout"), 1);
    assert_eq!(exec_total("met_ok", "refused"), 1);
    assert_eq!(exec_total("met_ap", "denied"), 1);
    assert!(exec_total("unknown", "refused") > unknown_before, "an unregistered name is counted under `unknown`, never under its own name");
    assert_eq!(exec_total("met_missing", "refused"), 0);
    let text = kubeclaw_coordinator::metrics::render_all();
    assert!(text.contains("# TYPE kubeclaw_sandbox_exec_total counter"), "{text}");
    assert!(text.contains("kubeclaw_sandbox_exec_total{sandbox=\"met_ok\",outcome=\"ok\"} 1"), "{text}");
    assert!(!text.contains("met_missing"));
}

// ---------- subagent runs ----------

enum Script {
    Events(Vec<StreamEvent>),
}

/// The parent's requests go to the scripted `FakeLlm`; a run's take the next script registered under its task text.
struct Router {
    parent: FakeLlm,
    runs: Mutex<HashMap<String, VecDeque<Script>>>,
    run_reqs: Mutex<Vec<CompletionRequest>>,
}

#[async_trait]
impl LlmProvider for Router {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if !req.system.as_deref().is_some_and(|s| s.starts_with(SYSTEM_PREFIX)) {
            return self.parent.complete(req).await;
        }
        let task = req.messages.first().and_then(|m| m.content.as_str()).unwrap_or_default().to_string();
        self.run_reqs.lock().unwrap().push(req);
        let turn = self.runs.lock().unwrap().get_mut(&task).and_then(VecDeque::pop_front);
        let Script::Events(events) = turn.ok_or_else(|| anyhow::anyhow!("Router: no scripted turn for the run of {task:?}"))?;
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok).collect::<Vec<_>>())))
    }
    fn supports_images(&self) -> bool {
        true
    }
}

fn text_turn(t: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }]
}

struct BgW {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    router: Arc<Router>,
    jobs: Arc<FakeJobRunner>,
    deps: Arc<TurnDeps>,
}

/// alice with `start_agent`, the sandbox `bg_box` (approval always) and one profile per entry of `profiles` (`(name, tools)`). The parent
/// starts each profile once, with the task `task-<profile>`; runs answer with `run_scripts` (by task).
async fn bg_world(profiles: &[(&str, Vec<&str>)], run_scripts: Vec<(String, Vec<Vec<StreamEvent>>)>) -> BgW {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    kubeclaw_store::sandbox::put(&pool, &manifest(&sb("bg_box", "always", any()))).await.unwrap();
    grant_both(&pool, &alice, CHAN, "sandbox:bg_box").await;
    grant_both(&pool, &alice, CHAN, &format!("tool:{START}")).await;
    for (name, tools) in profiles {
        agent_profile::put(
            &pool,
            &AgentProfile {
                name: name.to_string(),
                description: format!("the {name} profile"),
                system_prompt: "Be brief.".to_string(),
                model: None,
                tools: tools.iter().map(|t| t.to_string()).collect(),
                max_iterations: 10,
                max_output_tokens: None,
                timeout_seconds: 300,
                default_deadline_seconds: 3600,
                thinking_budget_tokens: None,
                modes: AgentMode::Both,
                updated_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();
        grant_both(&pool, &alice, CHAN, &format!("agent:{name}")).await;
    }
    let parent_calls: Vec<StreamEvent> = profiles
        .iter()
        .map(|(name, _)| StreamEvent::ToolCall { id: format!("s-{name}"), name: START.into(), arguments: json!({"profile": name, "task": format!("task-{name}")}) })
        .collect();
    let router = Arc::new(Router {
        parent: FakeLlm::scripted(vec![batch(parent_calls), text_turn("started")]),
        runs: Mutex::new(run_scripts.into_iter().map(|(t, s)| (t, s.into_iter().map(Script::Events).collect())).collect()),
        run_reqs: Mutex::default(),
    });
    let jobs = Arc::new(FakeJobRunner::new(HashMap::from([("sandbox-bg_box".to_string(), exec_ok("sandbox-out"))])));
    let sink = Arc::new(Sink::default());
    let mut d = rich_deps(pool.clone(), router.clone(), Arc::new(FakeCapability::new(vec![], HashMap::<String, CallResult>::new())), sink);
    d.jobs = jobs.clone();
    d.turn_control = Arc::new(TurnControl::default().with_sandbox_exec(true));
    d.background = Arc::new(BackgroundJobs::new(BackgroundConfig { poll_interval: Duration::from_millis(25), agent_run_max_resumes: 0, ..Default::default() }));
    BgW { pool, _g: g, alice, router, jobs, deps: Arc::new(d) }
}

async fn start_all(w: &BgW) {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, "thread-1").await;
    ctx.kind = TurnKind::Inbound;
    tokio::time::timeout(HANG, run_turn(&w.deps, ctx, Some("hi".to_string()), Vec::new())).await.expect("run_turn must not hang").expect("run_turn");
    tokio::time::timeout(HANG, agent_pass(&w.deps)).await.expect("the agent pass must not hang");
    tokio::time::timeout(HANG, w.deps.background.wait_agents_idle()).await.expect("the background runs drain");
}

async fn effective_tools(w: &BgW, profile: &str) -> Vec<String> {
    let v: Value = sqlx::query_scalar("SELECT effective_tools FROM agent_run WHERE profile = $1").bind(profile).fetch_one(&w.pool).await.unwrap();
    v.as_array().unwrap().iter().map(|t| t.as_str().unwrap().to_string()).collect()
}

fn run_tool_names(w: &BgW) -> Vec<String> {
    w.router.run_reqs.lock().unwrap().iter().flat_map(|r| r.tools.iter().map(|t| t.name.clone())).collect()
}

#[tokio::test]
async fn a_background_run_that_names_the_tool_parks_on_the_sandbox_approval() {
    let call_box = vec![StreamEvent::ToolCall { id: "x1".into(), name: SANDBOX_EXEC_TOOL.into(), arguments: args("bg_box", json!(["/bin/ls"])) }, StreamEvent::End { stop_reason: "tool_use".into() }];
    let w = bg_world(&[("sbx_named", vec![SANDBOX_EXEC_TOOL])], vec![("task-sbx_named".into(), vec![call_box])]).await;
    start_all(&w).await;

    assert_eq!(effective_tools(&w, "sbx_named").await, [SANDBOX_EXEC_TOOL]);
    assert!(run_tool_names(&w).contains(&SANDBOX_EXEC_TOOL.to_string()), "the run's model was offered it: {:?}", run_tool_names(&w));
    let status: String = sqlx::query_scalar("SELECT status FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!(status, "waiting", "the run parked");
    let (state, parked, tool, source, reasons): (String, bool, String, Value, Value) =
        sqlx::query_as("SELECT state, parked, tool, source, reasons FROM approval_request").fetch_one(&w.pool).await.unwrap();
    assert_eq!((state.as_str(), parked, tool.as_str()), ("pending", true, SANDBOX_EXEC_TOOL));
    assert_eq!(source, json!({"kind": "sandbox"}));
    assert_eq!(reasons, json!([{"kind": "sandbox_approval"}]));
    let parked_call: Value = sqlx::query_scalar("SELECT parked_call FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert!(parked_call["canonical_args"].as_str().unwrap().contains("\"argv\":[\"/bin/ls\"]"), "{parked_call}");
    assert!(w.jobs.received().is_empty(), "nothing ran");
}

/// The agent tools named where they were not offered: inside a background run `start_agent` can never be used and `run_agent` needs a
/// nesting profile; on a turn with no agent grant the generic reason names no profile.
#[tokio::test]
async fn a_call_to_an_agent_tool_when_it_was_not_offered_says_why() {
    const RUN: &str = "kubeclaw/run_agent";
    let calls = vec![
        StreamEvent::ToolCall { id: "a1".into(), name: START.into(), arguments: json!({"profile": "agt_flat", "task": "x"}) },
        StreamEvent::ToolCall { id: "a2".into(), name: RUN.into(), arguments: json!({"profile": "agt_flat", "task": "x"}) },
        StreamEvent::End { stop_reason: "tool_use".into() },
    ];
    let w = bg_world(&[("agt_flat", vec![])], vec![("task-agt_flat".into(), vec![calls, text_turn("done")])]).await;
    start_all(&w).await;
    let last = w.router.run_reqs.lock().unwrap().last().cloned().expect("the run asked its model twice");
    let not_offered = |tool: &str, reason: &str| format!("{tool} is not offered on this turn: {reason}");
    assert_eq!(result_text(&last, "a1"), not_offered(START, kubeclaw_coordinator::turn::tools::AGENT_NO_BACKGROUND_IN_RUN));
    assert_eq!(result_text(&last, "a2"), not_offered(RUN, kubeclaw_coordinator::turn::tools::AGENT_NO_NESTING));

    let w = world(vec![batch(vec![StreamEvent::ToolCall { id: "a3".into(), name: RUN.into(), arguments: json!({"profile": "secret_prof", "task": "x"}) }]), done()], vec![], Opts::default()).await;
    run(&w).await;
    let (text, is_error) = seen(&w, "a3");
    assert_eq!((text.as_str(), is_error), (not_offered(RUN, kubeclaw_coordinator::turn::tools::AGENT_NONE_AVAILABLE).as_str(), true));
    assert!(!text.contains("secret_prof"), "{text}");
}

#[tokio::test]
async fn a_profile_with_a_star_never_gets_the_sandbox_tool() {
    let w = bg_world(
        &[("sbx_star", vec!["*"]), ("sbx_exact", vec![SANDBOX_EXEC_TOOL])],
        vec![("task-sbx_star".into(), vec![text_turn("no tools")]), ("task-sbx_exact".into(), vec![text_turn("ok")])],
    )
    .await;
    start_all(&w).await;
    assert_eq!(effective_tools(&w, "sbx_star").await, Vec::<String>::new(), "`*` selects no sandbox tool");
    assert_eq!(effective_tools(&w, "sbx_exact").await, [SANDBOX_EXEC_TOOL], "the control: the exact name does");
    // The run of the `*` profile was handed no tool at all.
    let star_task = "task-sbx_star";
    let star_tools: Vec<Vec<String>> = w
        .router
        .run_reqs
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.messages.first().and_then(|m| m.content.as_str()) == Some(star_task))
        .map(|r| r.tools.iter().map(|t| t.name.clone()).collect())
        .collect();
    assert!(!star_tools.is_empty() && star_tools.iter().all(Vec::is_empty), "{star_tools:?}");
}

#[tokio::test]
async fn a_sandbox_call_registers_its_job_before_the_runner_is_entered() {
    let w = world(vec![batch(vec![call("c-reg", args("reg_sb", json!(["/bin/cat"])))]), done()], vec![sb("reg_sb", "never", any())], Opts::default()).await;
    w.jobs.probe_egress_workloads(w.pool.clone());
    run(&w).await;
    let ids = w.jobs.job_ids_for("sandbox-reg_sb");
    assert_eq!(ids.len(), 1);
    let (Some(job), registered) = ids[0] else { panic!("no job id: {ids:?}") };
    assert_eq!(registered, Some(true), "the row existed when the runner was entered");
    let row: (uuid::Uuid, Option<String>, Option<String>) =
        sqlx::query_as("SELECT principal, call_id, tool FROM egress_workload WHERE job_id = $1").bind(job).fetch_one(&w.pool).await.unwrap();
    assert_eq!(row, (w.alice.0, Some("c-reg".into()), Some("sandbox-reg_sb".into())));
}

// ---------- E2: tagging a failed sandbox Job with the broker's refusals ----------

/// Ingests broker refusals for the Job of `sandbox` once its id is known (the turn registers its workload before the runner is entered).
fn emit_for(w: &W, sandbox: &str, after: Duration) -> tokio::task::JoinHandle<()> {
    let (pool, jobs, user, row) = (w.pool.clone(), w.jobs.clone(), w.alice.0, format!("sandbox-{sandbox}"));
    tokio::spawn(async move {
        let give_up = std::time::Instant::now() + Duration::from_secs(20);
        let job = loop {
            if let Some((Some(job), _)) = jobs.job_ids_for(&row).first().copied() {
                break job;
            }
            assert!(std::time::Instant::now() < give_up, "the Job never ran");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        tokio::time::sleep(after).await;
        let ev = kubeclaw_store::egress::NewEvent {
            source: "broker",
            entry: "web".into(),
            dest: "evil.example:443".into(),
            reason: "deny_list".into(),
            workload: Some(job.to_string()),
            principal: Some(user),
            turn: None,
            at: chrono::Utc::now(),
            count: 2,
        };
        kubeclaw_store::egress::ingest(&pool, &[ev]).await.expect("ingest");
    })
}

const SB_NOTE: &str = "[network: outbound connections were refused (destination blocked by policy)]";

#[tokio::test]
async fn a_failed_network_sandbox_job_with_events_carries_the_note_and_the_tag() {
    let sbx = sb("tag_net_sb", "never", any()).net("broker").canned(exec_nonzero());
    let opts = Opts { grace: Some(Duration::from_secs(5)), ..Opts::default() };
    let w = world(vec![batch(vec![call("c1", args("tag_net_sb", json!(["/bin/cat"])))]), done()], vec![sbx], opts).await;
    let h = emit_for(&w, "tag_net_sb", Duration::from_millis(150));
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    ctx.native_identity = Some(NATIVE.to_string());
    let turn_id = ctx.turn_id.0.clone();
    run_turn(&w.deps, ctx, Some("go".into()), Vec::new()).await.expect("run_turn");
    h.await.unwrap();
    let (text, is_error) = seen(&w, "c1");
    assert!(is_error && text.ends_with(&format!("\n{SB_NOTE}")) && text.contains("boom"), "{text}");
    let reader = kubeclaw_coordinator::activity::access::Reader { principal: w.alice, admin: false, members: Default::default() };
    let denied = w.deps.turn_control.activity().turn_view(&reader, &turn_id).expect("the owner sees the entry").events.iter().find_map(|e| match &e.body {
        kubeclaw_coordinator::activity::event::EventBody::ToolFinished { egress_denied, .. } => egress_denied.clone(),
        _ => None,
    });
    assert_eq!(denied.expect("tagged").count, 2);
}

#[tokio::test]
async fn a_failed_none_network_sandbox_job_does_not_wait_and_is_not_tagged() {
    let grace = Duration::from_secs(4);
    let sbx = sb("tag_none_sb", "never", any()).canned(exec_nonzero());
    let opts = Opts { grace: Some(grace), ..Opts::default() };
    let w = world(vec![batch(vec![call("c1", args("tag_none_sb", json!(["/bin/cat"])))]), done()], vec![sbx], opts).await;
    let h = emit_for(&w, "tag_none_sb", Duration::from_millis(500));
    let start = std::time::Instant::now();
    run(&w).await;
    let took = start.elapsed();
    h.await.unwrap();
    assert!(took < grace, "network none declares no egress: {took:?}");
    let (text, is_error) = seen(&w, "c1");
    assert!(is_error && !text.contains("[network:"), "{text}");
}

/// With the live-Job registry unreachable, a `network: none` sandbox (which mints no token) still runs, and a sandbox with a network
/// (which holds a token) is refused before its Job exists.
#[tokio::test]
async fn a_failing_registry_still_runs_a_none_sandbox_and_refuses_a_network_one() {
    let none = sb("reg_none_sb", "never", any()).canned(exec_ok("ran"));
    let net = sb("reg_net_sb", "never", any()).net("broker").canned(exec_ok("ran"));
    let script = vec![
        batch(vec![call("c1", args("reg_none_sb", json!(["/bin/cat"]))), call("c2", args("reg_net_sb", json!(["/bin/cat"])))]),
        done(),
    ];
    let w = world(script, vec![none, net], Opts::default()).await;
    sqlx::query("ALTER TABLE egress_workload RENAME TO egress_workload_gone").execute(&w.pool).await.unwrap();
    run(&w).await;
    let (text, is_error) = seen(&w, "c1");
    assert!(!is_error && text.contains("ran"), "{text}");
    assert_eq!(seen(&w, "c2"), ("tool sandbox-reg_net_sb could not be run: the job could not be registered".to_string(), true));
}
