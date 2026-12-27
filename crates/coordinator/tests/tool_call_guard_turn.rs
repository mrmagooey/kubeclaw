//! The `kubeclaw.on_tool_call` guard through a real `run_turn` (docs/specs/2026-10-30-v2-tool-call-guard.md 4-7): real Postgres,
//! `FakeLlm`, `FakeCapability` answering per (endpoint, tool), `FakeJobRunner` for registry tools. Capabilities: `mail` (tools
//! `send`, approval-gated, schema `{to: string}` required; and `peek`, free schema) and guards `ga`, `gb`, `gr` each at
//! `http://<name>.test/mcp`, granted to alice on `chan-1` unless a spec says otherwise. Registry tools `plain` and `bg`
//! (background); builtin `ping`.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{done, grant_both, insert_background_tool, insert_tool, result_block, result_text, rich_deps, task_world, turn_ctx};
use kubeclaw_coordinator::capability::fake::Responded;
use kubeclaw_coordinator::jobs::JobResult;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::approval::{arguments_sha256, canonical_args, Decision};
use kubeclaw_coordinator::turn::hooks::rewrite_digest;
use kubeclaw_coordinator::turn::control::{Admission, Entered, Owner, SlotKey, TurnControl};
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::turn::{OutboundRich, TurnKind};
use kubeclaw_coordinator::{
    run_turn, CallResult, FakeCapability, FakeJobRunner, McpTool, OutboundSink, RouteOutcome, TurnContext, TurnDeps,
};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;

const CHAN: &str = "chan-1";
const NATIVE: &str = "alice-native";
const CALL: &str = "kubeclaw.on_tool_call";
const RES: &str = "kubeclaw.on_tool_result";
const HANG: Duration = Duration::from_secs(30);

// ---------- harness ----------

/// Records every ephemeral prompt (the approval prompt rides `send_ephemeral_reply`).
struct Sink {
    prompts: Mutex<Vec<String>>,
}
impl Sink {
    fn new() -> Arc<Self> {
        Arc::new(Sink { prompts: Default::default() })
    }
    fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }
}
#[async_trait::async_trait]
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
    async fn send_end_coded(&self, _t: &str, _code: &str, _m: &str) -> anyhow::Result<RouteOutcome> {
        Ok(RouteOutcome::Delivered)
    }
    async fn send_ephemeral_reply(&self, _running: &str, _fresh: &str, _conv: &str, text: &str) -> RouteOutcome {
        self.prompts.lock().unwrap().push(text.to_string());
        RouteOutcome::Delivered
    }
}

struct Ping;
#[async_trait::async_trait]
impl BuiltinTool for Ping {
    fn name(&self) -> &'static str {
        "ping"
    }
    fn description(&self) -> &'static str {
        "ping"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, _c: &TurnContext, _a: Value, _m: CallMeta) -> anyhow::Result<Value> {
        Ok(json!({"pong": true}))
    }
}

struct GuardSpec {
    name: &'static str,
    hooks: &'static [&'static str],
    hook_config: Value,
    granted: bool,
}

/// An `on_tool_call` guard with the given `hook_config` entry, granted.
fn guard(name: &'static str, cfg: Value) -> GuardSpec {
    GuardSpec { name, hooks: &[CALL], hook_config: json!({ CALL: cfg }), granted: true }
}
/// A result guard (`include_content`) so a test can see what it is sent.
fn result_guard(name: &'static str) -> GuardSpec {
    GuardSpec { name, hooks: &[RES], hook_config: json!({ RES: {"include_content": true} }), granted: true }
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    sink: Arc<Sink>,
    cap: Arc<FakeCapability>,
    jobs: Arc<FakeJobRunner>,
    llm: Arc<FakeLlm>,
    deps: Arc<TurnDeps>,
}

fn ep(name: &str) -> String {
    format!("http://{name}.test/mcp")
}
fn ok_text(s: &str) -> CallResult {
    CallResult { content: json!([{"type": "text", "text": s}]), is_error: false, structured_content: None }
}
fn send_tool() -> McpTool {
    McpTool {
        name: "send".into(),
        description: "d".into(),
        input_schema: json!({"type": "object", "required": ["to"], "properties": {"to": {"type": "string"}}}), title: None, output_schema: None, annotations: None,
    }
}
fn peek_tool() -> McpTool {
    McpTool { name: "peek".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }
}
/// `mail`: `send` answers `mail-sent`, `peek` answers `peeked`.
fn mail_cap() -> FakeCapability {
    FakeCapability::new(
        vec![send_tool(), peek_tool()],
        HashMap::from([("send".to_string(), ok_text("mail-sent")), ("peek".to_string(), ok_text("peeked"))]),
    )
}
/// `guard` answers its `on_tool_call` with `meta` (None = pass).
fn answer(cap: FakeCapability, guard: &str, meta: Option<Value>) -> FakeCapability {
    cap.with_endpoint_answer(&ep(guard), CALL, CallResult { content: json!([]), is_error: false, structured_content: None }, meta)
}
fn deny_meta(msg: Option<&str>) -> Option<Value> {
    let mut m = json!({"kubeclaw/verdict": "deny"});
    if let Some(t) = msg {
        m["kubeclaw/user_message"] = json!(t);
    }
    Some(m)
}
fn rewrite_meta(args: Value) -> Option<Value> {
    Some(json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": args}))
}

fn call(id: &str, name: &str, args: Value) -> StreamEvent {
    StreamEvent::ToolCall { id: id.into(), name: name.into(), arguments: args }
}
/// One assistant message making all `calls`.
fn batch(calls: Vec<StreamEvent>) -> Vec<StreamEvent> {
    let mut v = calls;
    v.push(StreamEvent::End { stop_reason: "tool_use".into() });
    v
}

/// alice on `chan-1` with `mail` (send gated), registry tools `plain` and `bg`, builtin `ping`, and the given guards.
async fn world_with(script: Vec<Vec<StreamEvent>>, guards: &[GuardSpec], cap: FakeCapability, approval_timeout: Duration) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    common::seed_capability(&pool, "mail", &ep("mail"), &[]).await;
    sqlx::query("UPDATE capability_manifest SET approval_tools = '[\"send\"]'::jsonb WHERE name = 'mail'")
        .execute(&pool)
        .await
        .unwrap();
    insert_tool(&pool, "plain").await;
    insert_background_tool(&pool, "bg", 3600, json!({})).await;
    for res in ["capability:mail", "tool:plain", "tool:bg", "tool:ping"] {
        grant_both(&pool, &t.principal, CHAN, res).await;
    }
    for s in guards {
        common::seed_capability(&pool, s.name, &ep(s.name), s.hooks).await;
        sqlx::query("UPDATE capability_manifest SET hook_config = $2 WHERE name = $1")
            .bind(s.name)
            .bind(&s.hook_config)
            .execute(&pool)
            .await
            .unwrap();
        if s.granted {
            grant_both(&pool, &t.principal, CHAN, &format!("capability:{}", s.name)).await;
        }
    }
    let canned = HashMap::from([(
        "plain".to_string(),
        JobResult::Ok(json!({"content": [{"type": "text", "text": "plain-out"}], "isError": false})),
    )]);
    let jobs = Arc::new(FakeJobRunner::new(canned));
    let sink = Sink::new();
    let llm = Arc::new(FakeLlm::scripted(script));
    let cap = Arc::new(cap);
    let mut d = rich_deps(pool.clone(), llm.clone(), cap.clone(), sink.clone());
    d.jobs = jobs.clone();
    d.builtins = vec![Arc::new(Ping)];
    d.turn_control = Arc::new(TurnControl::default().with_approval_timeout(approval_timeout));
    W { pool, _g: g, alice: t.principal, sink, cap, jobs, llm, deps: Arc::new(d) }
}

async fn world(script: Vec<Vec<StreamEvent>>, guards: &[GuardSpec], cap: FakeCapability) -> W {
    world_with(script, guards, cap, Duration::from_secs(60)).await
}

/// One turn of `kind` in conversation `conv`, no approval slot (for flows that never prompt).
async fn run_kind(w: &W, kind: TurnKind, conv: &str) {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.kind = kind;
    ctx.native_identity = Some(NATIVE.to_string());
    run_turn(&w.deps, ctx, Some("go".into()), Vec::new()).await.expect("run_turn");
}

async fn run(w: &W) {
    run_kind(w, TurnKind::Inbound, "c1").await;
}

fn owner(w: &W) -> Owner {
    Owner::new(w.alice, NATIVE)
}
fn key(conv: &str) -> SlotKey {
    SlotKey::new(CHAN, conv)
}

struct Running {
    handle: tokio::task::JoinHandle<anyhow::Result<RouteOutcome>>,
    conv: String,
}

/// Admits and spawns one inbound turn that can wait for an approval decision.
async fn spawn_turn(w: &W, conv: &str) -> Running {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.native_identity = Some(NATIVE.to_string());
    let turn_id = ctx.turn_id.0.clone();
    let slot = match w.deps.turn_control.enter(
        key(conv),
        Admission { turn_id, owner: owner(w), idempotency_key: None },
    ) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    };
    let deps = w.deps.clone();
    let handle = tokio::spawn(async move {
        let _slot = slot;
        run_turn(&deps, ctx, Some("go".into()), Vec::new()).await
    });
    Running { handle, conv: conv.to_string() }
}

/// Waits (bounded) for the `n`-th prompt and returns `(code, full text)`.
async fn prompt(w: &W, n: usize) -> (String, String) {
    tokio::time::timeout(HANG, async {
        loop {
            if let Some(text) = w.sink.prompts().get(n - 1) {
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
    common::decide_code(&w.deps, &key(conv), &owner(w), code, d).await.expect("decide");
}

async fn finish(r: Running) {
    tokio::time::timeout(HANG, r.handle).await.expect("turn hung").unwrap().expect("run_turn");
    let _ = r.conv;
}

/// The tool_result the MODEL saw for `id` on request `req_idx`, as (text, is_error).
fn seen(w: &W, req_idx: usize, id: &str) -> (String, bool) {
    let req = &w.llm.requests()[req_idx];
    (result_text(req, id), result_block(req, id)["is_error"].as_bool().unwrap_or(false))
}

/// How many times `mail.send` was actually called.
fn sends(w: &W) -> usize {
    w.cap.calls().iter().filter(|(_, _, t)| t == "send").count()
}
/// How many times `guard` was asked about a tool call.
fn guard_calls(w: &W, guard: &str) -> usize {
    w.cap.calls().iter().filter(|(e, _, t)| e == &ep(guard) && t == CALL).count()
}
/// The arguments every call to `endpoint` received (hook calls included), in call order.
fn args_to(w: &W, endpoint: &str) -> Vec<Value> {
    w.cap.arguments().into_iter().filter(|(e, _)| e == endpoint).map(|(_, a)| a).collect()
}
/// The `arguments` mail.send received.
fn mail_args_seen(w: &W) -> Vec<Value> {
    args_to(w, &ep("mail"))
}

/// `(resource, verdict, reason)` of every guard audit row, the digest row's reason as it is stored.
async fn guard_audit_raw(w: &W) -> Vec<(String, String, String)> {
    sqlx::query_as("SELECT resource, verdict, reason FROM authz_audit WHERE resource LIKE 'guard:%' ORDER BY id")
        .fetch_all(&w.pool)
        .await
        .unwrap()
}
/// The reason of a digest row, without its 16 hex characters (`DIGEST`), once they are checked.
const DIGEST: &str = "call_rewritten_digest";
/// `guard_audit_raw` with each digest row's reason cut to `DIGEST` after checking it is `;args_sha256=` and 16 lowercase hex characters.
async fn guard_audit(w: &W) -> Vec<(String, String, String)> {
    guard_audit_raw(w)
        .await
        .into_iter()
        .map(|(r, v, reason)| match reason.strip_prefix("call_rewritten_digest;args_sha256=") {
            Some(hex) => {
                assert!(hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')), "{reason}");
                (r, v, DIGEST.to_string())
            }
            None => (r, v, reason),
        })
        .collect()
}
fn reasons(rows: &[(String, String, String)]) -> Vec<(&str, &str, &str)> {
    rows.iter().map(|r| (r.0.as_str(), r.1.as_str(), r.2.as_str())).collect()
}

/// Persisted rows of `role` in `conv`, as their JSON text.
async fn rows_of(w: &W, conv: &str, role: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT m.content::text FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = $1 AND c.conversation_ref = $2 AND m.role = $3 ORDER BY m.id",
    )
    .bind(CHAN)
    .bind(conv)
    .bind(role)
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

fn send_script(args: Value) -> Vec<Vec<StreamEvent>> {
    vec![batch(vec![call("c1", "mail__send", args)]), done()]
}
fn peek_script(args: Value) -> Vec<Vec<StreamEvent>> {
    vec![batch(vec![call("c1", "mail__peek", args)]), done()]
}

// ---------- deny ----------

#[tokio::test]
async fn a_deny_refuses_before_the_prompt_and_before_any_dial_and_audits() {
    let args = json!({"to": "evil@elsewhere.example"});
    let cap = answer(mail_cap(), "ga", deny_meta(Some("no external mail")));
    let w = world(send_script(args.clone()), &[guard("ga", json!({}))], cap).await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1"), ("tool call refused by ga: no external mail".to_string(), true));
    assert!(w.sink.prompts().is_empty(), "no approval prompt for a refused call");
    assert_eq!(sends(&w), 0, "the capability was never dialled");
    assert_eq!(guard_calls(&w, "ga"), 1, "positive control: the guard really was called");
    // the payload the guard saw, and the tool_use id in _meta
    let seen_by_guard = args_to(&w, &ep("ga"));
    assert_eq!(
        seen_by_guard[0],
        json!({"tool": "mail__send", "source": "capability", "turn_kind": "inbound", "arguments": args,
               "capability": "mail", "raw_tool": "send"})
    );
    let ctxs = w.cap.contexts();
    let guard_ctx = ctxs.iter().find(|(t, _)| t == CALL).expect("the guard call's context");
    assert_eq!(guard_ctx.1.tool_use_id.as_deref(), Some("c1"));
    assert_eq!(reasons(&guard_audit(&w).await), vec![("guard:ga", "deny", "call_denied")]);
    // arguments never reach the audit rows: scan every column of every row, next to a positive control proving the same scan
    // finds a marker that IS stored elsewhere (the message history keeps the model's original arguments)
    async fn found_in_audit(w: &W, needle: &str) -> bool {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM authz_audit a WHERE a::text LIKE '%' || $1 || '%')")
            .bind(needle)
            .fetch_one(&w.pool)
            .await
            .unwrap()
    }
    assert!(!found_in_audit(&w, "evil@elsewhere").await, "audit never carries the arguments");
    assert!(found_in_audit(&w, "guard:ga").await, "positive control: the scan sees a value that is in the audit");
    assert!(rows_of(&w, "c1", "assistant").await.join("\n").contains("evil@elsewhere"), "positive control: the marker is stored in history");
    // the turn goes on: the model got a tool_result and answered
    assert!(!rows_of(&w, "c1", "tool").await.is_empty());
}

#[tokio::test]
async fn a_deny_on_a_registry_tool_creates_no_job_and_a_pass_does() {
    // call 1 is denied by the content trigger, call 2 passes: the control proves FakeJobRunner can see a Job
    let cap = answer(mail_cap(), "ga", deny_meta(None));
    let w = world(
        vec![batch(vec![call("c1", "plain", json!({"x": 1}))]), done()],
        &[guard("ga", json!({}))],
        cap,
    )
    .await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1"), ("tool call refused by ga".to_string(), true));
    assert!(w.jobs.received().is_empty(), "no Job was run for a denied call");
    // control: the same world with a passing guard runs the Job
    let w2 = world(
        vec![batch(vec![call("c1", "plain", json!({"x": 1}))]), done()],
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", None),
    )
    .await;
    run(&w2).await;
    assert_eq!(w2.jobs.received().len(), 1, "positive control: a passing guard lets the Job run");
    assert!(seen(&w2, 1, "c1").0.contains("plain-out"));
    assert!(guard_audit(&w2).await.is_empty(), "pass writes nothing");
}

#[tokio::test]
async fn builtins_can_be_denied_but_not_rewritten() {
    // deny works on a builtin
    let w = world(
        vec![batch(vec![call("c1", "ping", json!({}))]), done()],
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", deny_meta(None)),
    )
    .await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1"), ("tool call refused by ga".to_string(), true));
    // a builtin's payload says so and carries no capability keys
    let payload = &args_to(&w, &ep("ga"))[0];
    assert_eq!((payload["source"].as_str(), payload.get("capability")), (Some("builtin"), None));
    // rewrite on a builtin is a failure: closed refuses, open passes the original through
    for (cfg, want_refused) in [(json!({}), true), (json!({"on_error": "open"}), false)] {
        let w = world(
            vec![batch(vec![call("c1", "ping", json!({}))]), done()],
            &[guard("ga", cfg.clone())],
            answer(mail_cap(), "ga", rewrite_meta(json!({"x": 1}))),
        )
        .await;
        run(&w).await;
        let (text, is_error) = seen(&w, 1, "c1");
        if want_refused {
            assert_eq!((text.as_str(), is_error), ("tool call refused: guard ga unavailable", true), "{cfg}");
            assert_eq!(reasons(&guard_audit(&w).await), vec![("guard:ga", "deny", "call_guard_failed")]);
        } else {
            assert!(text.contains("pong") && !text.contains("arguments were modified"), "{cfg}: {text}");
            assert!(guard_audit(&w).await.is_empty(), "an open failure writes no row");
        }
    }
    // non-object builtin arguments are representable in the payload (spec clarification 2)
    let w = world(
        vec![batch(vec![call("c1", "ping", json!([1, 2]))]), done()],
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", None),
    )
    .await;
    run(&w).await;
    assert_eq!(args_to(&w, &ep("ga"))[0]["arguments"], json!([1, 2]));
}

#[tokio::test]
async fn a_deny_message_is_sanitised_and_capped() {
    let long = format!("{}\u{202e}\u{200b}\nINJECT", "x".repeat(400));
    let w = world(
        peek_script(json!({})),
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", deny_meta(Some(&long))),
    )
    .await;
    run(&w).await;
    let (text, is_error) = seen(&w, 1, "c1");
    assert!(is_error);
    let msg = text.strip_prefix("tool call refused by ga: ").expect("message appended");
    assert_eq!(msg.chars().count(), 300);
    assert!(!msg.chars().any(|c| c.is_control() || c == '\u{202e}' || c == '\u{200b}'), "{msg:?}");
    assert!(!text.contains("INJECT"), "capped at 300 characters");
}

// ---------- rewrite ----------

#[tokio::test]
async fn a_rewrite_reaches_dispatch_history_keeps_the_original_and_the_result_guard_sees_the_note() {
    let original = json!({"to": "evil@elsewhere.example"});
    let rewritten = json!({"to": "safe@example.com"});
    // mail.send is approval-gated: approve it so it dispatches
    let cap = answer(mail_cap(), "ga", rewrite_meta(rewritten.clone())).with_endpoint_answer(
        &ep("gr"),
        RES,
        CallResult { content: json!([]), is_error: false, structured_content: None },
        None,
    );
    let w = world(send_script(original.clone()), &[guard("ga", json!({})), result_guard("gr")], cap).await;
    let r = spawn_turn(&w, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(sends(&w), 1);
    assert_eq!(mail_args_seen(&w), vec![rewritten.clone()], "dispatch received the rewritten arguments");
    let (text, is_error) = seen(&w, 1, "c1");
    assert!(!is_error);
    assert!(text.starts_with("arguments were modified by guard ga"), "the note comes first: {text}");
    assert!(text.contains("mail-sent"));
    // the result guard saw the note (it runs after the prepend)
    let res_args = args_to(&w, &ep("gr"));
    assert_eq!(res_args.len(), 1, "positive control: the result guard ran");
    assert_eq!(res_args[0]["content"][0]["text"], "arguments were modified by guard ga");
    // history keeps the model's original tool_use arguments
    let assistant = rows_of(&w, "c1", "assistant").await.join("\n");
    assert!(assistant.contains("evil@elsewhere.example") && !assistant.contains("safe@example.com"), "{assistant}");
    // audit: an allow row
    assert_eq!(reasons(&guard_audit(&w).await), vec![("guard:ga", "allow", "call_rewritten"), ("guard:ga", "allow", DIGEST)]);
}

#[tokio::test]
async fn the_approval_prompt_shows_the_rewritten_arguments_and_the_note() {
    let rewritten = json!({"to": "safe@example.com"});
    let w = world(
        send_script(json!({"to": "evil@elsewhere.example"})),
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", rewrite_meta(rewritten.clone())),
    )
    .await;
    let r = spawn_turn(&w, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains(&canonical_args(&rewritten)), "{text}");
    assert!(text.contains("\narguments were modified by guard ga\n"), "the note is its own line: {text}");
    assert!(!text.contains("evil@elsewhere"), "the model's original arguments are not shown: {text}");
    assert_eq!(sends(&w), 0, "nothing ran before the decision");
    decide(&w, "c1", &code, Decision::Deny).await;
    finish(r).await;
    assert_eq!(sends(&w), 0, "a declined rewritten call never runs");
    assert!(seen(&w, 1, "c1").0.contains("declined"), "{:?}", seen(&w, 1, "c1"));
    // control: a PASSING guard shows no note
    let w2 = world(
        send_script(json!({"to": "a@example.com"})),
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", None),
    )
    .await;
    let r = spawn_turn(&w2, "c1").await;
    let (code, text) = prompt(&w2, 1).await;
    assert!(!text.contains("arguments were modified"), "{text}");
    decide(&w2, "c1", &code, Decision::Deny).await;
    finish(r).await;
}

/// Review focus 1: bidi characters in a rewrite are escaped in the prompt, so the shown text cannot differ from what runs.
#[tokio::test]
async fn a_bidi_rewrite_is_escaped_in_the_approval_prompt() {
    let rewritten = json!({"to": "a\u{202e}moc.elpmaxe@b"});
    let w = world(
        send_script(json!({"to": "x@example.com"})),
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", rewrite_meta(rewritten.clone())),
    )
    .await;
    let r = spawn_turn(&w, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains("\\u202e") && !text.contains('\u{202e}'), "{text}");
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(mail_args_seen(&w), vec![rewritten], "what ran is the exact value, bidi character included");
}

#[tokio::test]
async fn a_schema_invalid_rewrite_follows_on_error() {
    // mail.send requires `to`; the rewrite drops it
    for (cfg, closed) in [(json!({}), true), (json!({"on_error": "open"}), false)] {
        let original = json!({"to": "a@example.com"});
        let w = world(
            send_script(original.clone()),
            &[guard("ga", cfg.clone())],
            answer(mail_cap(), "ga", rewrite_meta(json!({"cc": "x"}))),
        )
        .await;
        let r = spawn_turn(&w, "c1").await;
        if closed {
            finish(r).await;
            assert_eq!(seen(&w, 1, "c1"), ("tool call refused: guard ga unavailable".to_string(), true));
            assert!(w.sink.prompts().is_empty(), "refused before the prompt");
            assert_eq!(sends(&w), 0);
            assert_eq!(reasons(&guard_audit(&w).await), vec![("guard:ga", "deny", "call_guard_failed")]);
        } else {
            // open: the ORIGINAL arguments continue to the approval gate and dispatch
            let (code, text) = prompt(&w, 1).await;
            assert!(text.contains(&canonical_args(&original)) && !text.contains("arguments were modified"), "{text}");
            decide(&w, "c1", &code, Decision::Approve).await;
            finish(r).await;
            assert_eq!(mail_args_seen(&w), vec![original]);
            assert!(guard_audit(&w).await.is_empty(), "an open failure writes no row");
        }
    }
}

/// Review focus 2.
#[tokio::test]
async fn an_identical_rewrite_still_carries_the_note_and_the_audit_row() {
    let args = json!({"to": "a@example.com"});
    let w = world(
        peek_script(args.clone()),
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", rewrite_meta(args.clone())),
    )
    .await;
    run(&w).await;
    let (text, is_error) = seen(&w, 1, "c1");
    assert!(!is_error && text.starts_with("arguments were modified by guard ga"), "{text}");
    assert_eq!(reasons(&guard_audit(&w).await), vec![("guard:ga", "allow", "call_rewritten"), ("guard:ga", "allow", DIGEST)]);
    // two guards returning the identical rewrite still disagree
    let cap = answer(answer(mail_cap(), "ga", rewrite_meta(args.clone())), "gb", rewrite_meta(args));
    let w = world(peek_script(json!({})), &[guard("ga", json!({})), guard("gb", json!({}))], cap).await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1"), ("tool call refused: guards disagree".to_string(), true));
    assert_eq!(
        reasons(&guard_audit(&w).await),
        vec![("guard:ga", "deny", "call_ambiguous"), ("guard:gb", "deny", "call_ambiguous")]
    );
    assert_eq!(w.cap.calls().iter().filter(|(_, _, t)| t == "peek").count(), 0, "nothing was dialled");
}

// ---------- failures, timeouts and concurrency ----------

/// Review focus 3.
#[tokio::test]
async fn a_closed_timeout_beats_a_concurrent_rewrite_and_an_open_timeout_does_not() {
    let rewritten = json!({"k": "v"});
    for (gb_cfg, refused) in [
        (json!({"budget_secs": 1}), true),
        (json!({"budget_secs": 1, "on_error": "open"}), false),
    ] {
        let cap = answer(answer(mail_cap(), "ga", rewrite_meta(rewritten.clone())), "gb", None)
            .with_delay(&ep("gb"), Duration::from_secs(2));
        let w = world(peek_script(json!({"k": "orig"})), &[guard("ga", json!({})), guard("gb", gb_cfg.clone())], cap).await;
        let started = std::time::Instant::now();
        run(&w).await;
        assert!(started.elapsed() < Duration::from_secs(10), "the phase is bounded by the largest budget");
        let (text, _) = seen(&w, 1, "c1");
        let audit = guard_audit(&w).await;
        if refused {
            assert_eq!(text, "tool call refused: guard gb unavailable", "{gb_cfg}");
            assert_eq!(reasons(&audit), vec![("guard:gb", "deny", "call_guard_failed")], "no call_rewritten row for the outranked rewrite");
            assert_eq!(w.cap.calls().iter().filter(|(_, _, t)| t == "peek").count(), 0);
        } else {
            assert!(text.starts_with("arguments were modified by guard ga"), "{gb_cfg}: {text}");
            assert_eq!(reasons(&audit), vec![("guard:ga", "allow", "call_rewritten"), ("guard:ga", "allow", DIGEST)], "the open timeout wrote no row of its own");
            assert_eq!(mail_args_seen(&w), vec![rewritten.clone()]);
        }
    }
}

#[tokio::test]
async fn a_deny_outranks_a_rewrite_and_writes_no_rewrite_row() {
    let cap = answer(answer(mail_cap(), "ga", rewrite_meta(json!({"k": "v"}))), "gb", deny_meta(None));
    let w = world(peek_script(json!({})), &[guard("ga", json!({})), guard("gb", json!({}))], cap).await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1").0, "tool call refused by gb");
    assert_eq!(reasons(&guard_audit(&w).await), vec![("guard:gb", "deny", "call_denied")]);
}

#[tokio::test]
async fn two_rewrites_disagree_and_the_first_denier_by_name_is_named() {
    let cap = answer(answer(mail_cap(), "ga", rewrite_meta(json!({"k": 1}))), "gb", rewrite_meta(json!({"k": 2})));
    let w = world(peek_script(json!({})), &[guard("ga", json!({})), guard("gb", json!({}))], cap).await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1"), ("tool call refused: guards disagree".to_string(), true));
    // two denies: the first by capability name
    let cap = answer(answer(mail_cap(), "ga", deny_meta(Some("a says no"))), "gb", deny_meta(Some("b says no")));
    let w = world(peek_script(json!({})), &[guard("gb", json!({})), guard("ga", json!({}))], cap).await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1").0, "tool call refused by ga: a says no");
}

#[tokio::test]
async fn failure_modes_follow_on_error_closed_by_default() {
    enum F {
        Transport,
        IsErrorNoVerdict,
        UnknownVerdict,
        ReplaceVerdict,
        RewriteWithoutArguments,
        RewriteNotAnObject,
    }
    for f in [F::Transport, F::IsErrorNoVerdict, F::UnknownVerdict, F::ReplaceVerdict, F::RewriteWithoutArguments, F::RewriteNotAnObject] {
        for (cfg, closed) in [(json!({}), true), (json!({"on_error": "open"}), false)] {
            let cap = match f {
                F::Transport => mail_cap(), // no canned answer for the guard: a transport error
                F::IsErrorNoVerdict => mail_cap().with_endpoint_answer(&ep("ga"), CALL, CallResult { content: json!([{"type": "text", "text": "boom"}]), is_error: true, structured_content: None }, None),
                F::UnknownVerdict => answer(mail_cap(), "ga", Some(json!({"kubeclaw/verdict": "allow"}))),
                F::ReplaceVerdict => answer(mail_cap(), "ga", Some(json!({"kubeclaw/verdict": "replace"}))),
                F::RewriteWithoutArguments => answer(mail_cap(), "ga", Some(json!({"kubeclaw/verdict": "rewrite"}))),
                F::RewriteNotAnObject => answer(mail_cap(), "ga", rewrite_meta(json!(["x"]))),
            };
            let w = world(peek_script(json!({})), &[guard("ga", cfg.clone())], cap).await;
            run(&w).await;
            let (text, _) = seen(&w, 1, "c1");
            if closed {
                assert_eq!(text, "tool call refused: guard ga unavailable", "{cfg}");
                assert_eq!(reasons(&guard_audit(&w).await), vec![("guard:ga", "deny", "call_guard_failed")]);
            } else {
                assert_eq!(text, "peeked", "{cfg}: an open failure lets the call through");
                assert!(guard_audit(&w).await.is_empty());
            }
        }
    }
}

#[tokio::test]
async fn a_guard_that_outlasts_its_budget_follows_on_error() {
    for (cfg, closed) in [(json!({"budget_secs": 1}), true), (json!({"budget_secs": 1, "on_error": "open"}), false)] {
        let cap = answer(mail_cap(), "ga", None).with_delay(&ep("ga"), Duration::from_secs(2));
        let w = world(peek_script(json!({})), &[guard("ga", cfg.clone())], cap).await;
        run(&w).await;
        let text = seen(&w, 1, "c1").0;
        if closed {
            assert_eq!(text, "tool call refused: guard ga unavailable", "{cfg}");
        } else {
            assert_eq!(text, "peeked", "{cfg}: the open timeout lets the call through");
        }
    }
}

// ---------- scope, order, kinds ----------

#[tokio::test]
async fn an_ungranted_principal_is_not_guarded() {
    let spec = GuardSpec { name: "ga", hooks: &[CALL], hook_config: json!({}), granted: false };
    let w = world(peek_script(json!({})), &[spec], answer(mail_cap(), "ga", deny_meta(None))).await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1").0, "peeked", "no grant, no guard");
    assert_eq!(guard_calls(&w, "ga"), 0, "the guard was never dialled");
    // control: the same guard WITH the grant does deny
    let w = world(peek_script(json!({})), &[guard("ga", json!({}))], answer(mail_cap(), "ga", deny_meta(None))).await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1").0, "tool call refused by ga");
}

#[tokio::test]
async fn invalid_and_unknown_calls_never_reach_the_guard() {
    // mail__send without its required `to` fails schema validation; `nope` is not a tool
    let w = world(
        vec![batch(vec![call("c1", "mail__send", json!({})), call("c2", "nope", json!({}))]), done()],
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", deny_meta(None)),
    )
    .await;
    run(&w).await;
    assert!(seen(&w, 1, "c1").0.contains("do not match its input schema"), "{:?}", seen(&w, 1, "c1"));
    assert_eq!(seen(&w, 1, "c2").0, "unknown tool nope");
    assert_eq!(guard_calls(&w, "ga"), 0, "the guard sees only validated arguments of real tools");
    // control: a valid call is guarded
    let w = world(peek_script(json!({})), &[guard("ga", json!({}))], answer(mail_cap(), "ga", deny_meta(None))).await;
    run(&w).await;
    assert_eq!(guard_calls(&w, "ga"), 1);
}

/// Review focus 5.
#[tokio::test]
async fn a_scheduled_turn_is_guarded_before_the_approval_gate_refuses_no_user() {
    // rewrite on a gated tool: the guard runs and is audited, then approval refuses NoUser: nothing is prompted or dispatched
    let w = world(
        send_script(json!({"to": "evil@elsewhere.example"})),
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", rewrite_meta(json!({"to": "safe@example.com"}))),
    )
    .await;
    run_kind(&w, TurnKind::Scheduled, "c1").await;
    assert_eq!(args_to(&w, &ep("ga"))[0]["turn_kind"], "scheduled");
    assert_eq!(seen(&w, 1, "c1").0, "This tool requires approval but no user is present to approve it.");
    assert!(w.sink.prompts().is_empty());
    assert_eq!(sends(&w), 0);
    assert_eq!(
        reasons(&guard_audit(&w).await),
        vec![("guard:ga", "allow", "call_rewritten"), ("guard:ga", "allow", DIGEST)],
        "the rewrite was audited even though a later gate refused (spec clarification 5)"
    );
    // a deny on a scheduled turn refuses at the guard, before approval would have
    let w = world(
        send_script(json!({"to": "x@example.com"})),
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", deny_meta(None)),
    )
    .await;
    run_kind(&w, TurnKind::Scheduled, "c1").await;
    assert_eq!(seen(&w, 1, "c1").0, "tool call refused by ga");
    // an ungated tool on a scheduled turn is rewritten and dispatched with no user involved
    let w = world(
        peek_script(json!({"k": "orig"})),
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", rewrite_meta(json!({"k": "new"}))),
    )
    .await;
    run_kind(&w, TurnKind::Scheduled, "c1").await;
    assert_eq!(mail_args_seen(&w), vec![json!({"k": "new"})]);
}

/// A task_result turn is guarded like any other: the guard sees `turn_kind: "task_result"` and a deny refuses the call.
#[tokio::test]
async fn a_task_result_turn_is_guarded() {
    // control: a passing guard is asked, with the task_result turn kind, and the call dispatches
    let w = world(peek_script(json!({"k": "v"})), &[guard("ga", json!({}))], answer(mail_cap(), "ga", None)).await;
    run_kind(&w, TurnKind::TaskResult, "c1").await;
    assert_eq!(guard_calls(&w, "ga"), 1);
    assert_eq!(args_to(&w, &ep("ga"))[0]["turn_kind"], "task_result");
    assert_eq!(mail_args_seen(&w), vec![json!({"k": "v"})], "control: a passing call dispatches");
    // a deny refuses the call on the same kind of turn
    let w = world(peek_script(json!({"k": "v"})), &[guard("ga", json!({}))], answer(mail_cap(), "ga", deny_meta(None))).await;
    run_kind(&w, TurnKind::TaskResult, "c1").await;
    assert_eq!(args_to(&w, &ep("ga"))[0]["turn_kind"], "task_result");
    assert_eq!(seen(&w, 1, "c1"), ("tool call refused by ga".to_string(), true));
    assert!(mail_args_seen(&w).is_empty(), "nothing was dialled");
}

/// A guard refusal never runs `on_tool_result` (`Refused` bypasses it); a passing call does, which is the positive control.
/// Expected failure under mutation (the Refused arm of `finish_call` also calls `run_tool_result_hooks`): the `gr` call
/// count after the deny is 1, not 0.
#[tokio::test]
async fn a_guard_deny_skips_the_result_guard() {
    let result_answer = |cap: FakeCapability| {
        cap.with_endpoint_answer(&ep("gr"), RES, CallResult { content: json!([]), is_error: false, structured_content: None }, None)
    };
    // positive control: a passing guard lets the call through and the result guard is invoked
    let w = world(
        peek_script(json!({})),
        &[guard("ga", json!({})), result_guard("gr")],
        result_answer(answer(mail_cap(), "ga", None)),
    )
    .await;
    run(&w).await;
    assert_eq!(args_to(&w, &ep("gr")).len(), 1, "control: the result guard sees a dispatched call");
    // a deny: refused with the deny text, the result guard is never invoked
    let w = world(
        peek_script(json!({})),
        &[guard("ga", json!({})), result_guard("gr")],
        result_answer(answer(mail_cap(), "ga", deny_meta(Some("no")))),
    )
    .await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1"), ("tool call refused by ga: no".to_string(), true));
    assert_eq!(guard_calls(&w, "ga"), 1);
    assert!(args_to(&w, &ep("gr")).is_empty(), "on_tool_result never ran for a refused call");
}

/// The `tool_invocation` quota is spent before the guard runs (D15), so a deny still costs one token (a passing call is the
/// positive control: it costs one too, so the probe sees consumption).
#[tokio::test]
async fn the_tool_invocation_quota_is_consumed_before_the_guard() {
    async fn tokens(w: &W) -> f64 {
        sqlx::query_scalar("SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'tool_invocation'")
            .bind(w.alice.0)
            .fetch_one(&w.pool)
            .await
            .unwrap()
    }
    async fn seed(w: &W) {
        sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'tool_invocation', 10, 10, 0)")
            .bind(w.alice.0)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    // control: a passing call consumes exactly one token, so the probe can see consumption
    let w = world(peek_script(json!({})), &[guard("ga", json!({}))], answer(mail_cap(), "ga", None)).await;
    seed(&w).await;
    run(&w).await;
    assert_eq!(tokens(&w).await, 9.0);
    // a denied call consumes one as well
    let w = world(peek_script(json!({})), &[guard("ga", json!({}))], answer(mail_cap(), "ga", deny_meta(None))).await;
    seed(&w).await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1").0, "tool call refused by ga");
    assert_eq!(guard_calls(&w, "ga"), 1);
    assert_eq!(tokens(&w).await, 9.0, "the deny still cost one tool_invocation");
}

// ---------- background, hostile content, ceilings ----------

/// Review focus 4.
#[tokio::test]
async fn a_background_tool_starts_with_the_rewritten_arguments_and_the_guard_runs_once() {
    let w = world(
        vec![batch(vec![call("c1", "bg", json!({"x": 1}))]), done()],
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", rewrite_meta(json!({"x": 2}))),
    )
    .await;
    run(&w).await;
    let started = w.jobs.started();
    assert_eq!(started.len(), 1, "exactly one background Job");
    assert_eq!(started[0].inv.arguments, json!({"x": 2}), "the Job was started with the rewritten arguments");
    assert_eq!(guard_calls(&w, "ga"), 1, "guarded when called, once");
    assert_eq!(args_to(&w, &ep("ga"))[0]["source"], "registry");
    let assistant = rows_of(&w, "c1", "assistant").await.join("\n");
    assert!(assistant.contains("\"x\":1") || assistant.contains("\"x\": 1"), "history keeps the original: {assistant}");
    assert!(seen(&w, 1, "c1").0.starts_with("arguments were modified by guard ga"), "the start ack carries the note");
    // control: a denied background call starts no Job
    let w = world(
        vec![batch(vec![call("c1", "bg", json!({"x": 1}))]), done()],
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", deny_meta(None)),
    )
    .await;
    run(&w).await;
    assert!(w.jobs.started().is_empty());
}

/// Review focus 1.
#[tokio::test]
async fn hostile_arguments_reach_the_guard_verbatim_and_a_boundary_rewrite_dispatches() {
    let deep = (0..64).fold(json!("leaf"), |v, _| json!([v]));
    let hostile = json!({"t": "a\u{202e}b\u{200b}c 😀 é", "deep": deep, "n": [1, 2.5, null, true]});
    let w = world(peek_script(hostile.clone()), &[guard("ga", json!({}))], answer(mail_cap(), "ga", None)).await;
    run(&w).await;
    assert_eq!(args_to(&w, &ep("ga"))[0]["arguments"], hostile, "verbatim, nesting and bidi included");
    // a passing guard leaves the arguments alone: peek (same endpoint as send) received them verbatim
    assert_eq!(mail_args_seen(&w), vec![hostile.clone()]);
    assert_eq!(seen(&w, 1, "c1").0, "peeked");
    // a rewrite of exactly 65 536 canonical bytes dispatches; one byte more is a failure
    let at = json!({"k": "a".repeat(65536 - 8)});
    assert_eq!(canonical_args(&at).len(), 65536);
    let w = world(peek_script(json!({})), &[guard("ga", json!({}))], answer(mail_cap(), "ga", rewrite_meta(at.clone()))).await;
    run(&w).await;
    assert_eq!(mail_args_seen(&w), vec![at], "65 536 bytes dispatched");
    let over = json!({"k": "a".repeat(65536 - 8 + 1)});
    let w = world(peek_script(json!({})), &[guard("ga", json!({}))], answer(mail_cap(), "ga", rewrite_meta(over))).await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1").0, "tool call refused: guard ga unavailable", "65 537 bytes is the row's failure");
}

#[tokio::test]
async fn a_large_rewrite_on_a_gated_tool_is_refused_by_the_approval_ceiling() {
    // 4 001..=65 536 canonical bytes pass the guard but not approval_gate's own ceiling (default 4 000 bytes, KUBECLAW_APPROVAL_MAX_ARGS_BYTES)
    let big = json!({"to": "x".repeat(4500)});
    let w = world(
        send_script(json!({"to": "a@example.com"})),
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", rewrite_meta(big)),
    )
    .await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1").0, "This tool call needs approval but its arguments are too large to review.");
    assert_eq!(sends(&w), 0);
    assert!(w.sink.prompts().is_empty());
    assert_eq!(reasons(&guard_audit(&w).await), vec![("guard:ga", "allow", "call_rewritten"), ("guard:ga", "allow", DIGEST)]);
}

#[tokio::test]
async fn the_guard_authorization_is_memoised_across_a_turns_calls() {
    // The guard is dialled once per call but authorized once per turn: the number of `invoke capability:ga` decisions a turn
    // writes does not grow with the number of calls (spec clarification 7). Measured as a difference so listing-time
    // authorizations of the same resource cancel out.
    async fn decisions(calls: usize) -> (usize, i64) {
        let evs: Vec<StreamEvent> = (0..calls).map(|i| call(&format!("c{i}"), "mail__peek", json!({}))).collect();
        let w = world(vec![batch(evs), done()], &[guard("ga", json!({}))], answer(mail_cap(), "ga", None)).await;
        run(&w).await;
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'capability:ga' AND verb = 'invoke'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
        (guard_calls(&w, "ga"), n)
    }
    let (calls1, n1) = decisions(1).await;
    let (calls3, n3) = decisions(3).await;
    assert_eq!((calls1, calls3), (1, 3), "positive control: the guard was dialled once per call");
    assert_eq!(n1, n3, "one authorization decision per turn, however many calls it makes");
}

// ---------- ask (docs/specs/2026-11-12-v2-tool-call-ask.md 3, 4.2, 4.4) ----------

fn ask_meta(reason: Option<&str>, args: Option<Value>) -> Option<Value> {
    let mut m = json!({"kubeclaw/verdict": "ask"});
    if let Some(t) = reason {
        m["kubeclaw/user_message"] = json!(t);
    }
    if let Some(a) = args {
        m["kubeclaw/arguments"] = a;
    }
    Some(m)
}

/// `(resource, verdict, reason)` of every approval audit row.
async fn approval_audit(w: &W) -> Vec<(String, String, String)> {
    sqlx::query_as("SELECT resource, verdict, reason FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id")
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

fn peeks(w: &W) -> usize {
    w.cap.calls().iter().filter(|(_, _, t)| t == "peek").count()
}

#[tokio::test]
async fn an_ask_on_an_ungated_tool_prompts_and_approve_runs_it() {
    let args = json!({"q": 1});
    let w = world(peek_script(args.clone()), &[guard("ga", json!({}))], answer(mail_cap(), "ga", ask_meta(None, None))).await;
    let r = spawn_turn(&w, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains("approval requested by guard ga"), "{text}");
    assert!(!text.contains("reason given by guard"), "{text}");
    assert_eq!(peeks(&w), 0, "nothing ran before the decision");
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(peeks(&w), 1, "dialled once");
    assert_eq!(mail_args_seen(&w), vec![args]);
    assert_eq!(seen(&w, 1, "c1").0, "peeked");
    assert_eq!(reasons(&guard_audit(&w).await), vec![("guard:ga", "allow", "call_asked")]);
    assert_eq!(reasons(&approval_audit(&w).await), vec![("approval:mail__peek", "allow", "approved")]);
}

#[tokio::test]
async fn an_ask_with_a_reason_shows_it_in_the_prompt() {
    let w = world(
        peek_script(json!({})),
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", ask_meta(Some("looks risky"), None)),
    )
    .await;
    let r = spawn_turn(&w, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains("\napproval requested by guard ga\n"), "{text}");
    assert!(text.contains("reason given by guard ga: \"looks risky\""), "{text}");
    decide(&w, "c1", &code, Decision::Deny).await;
    finish(r).await;
}

#[tokio::test]
async fn a_rewrite_and_ask_prompts_with_the_rewritten_arguments_and_both_lines() {
    let rewritten = json!({"to": "safe@example.com"});
    let w = world(
        // the ungated `peek` takes free-form arguments, so the rewrite is accepted whatever its shape
        peek_script(json!({"to": "evil@elsewhere.example"})),
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", ask_meta(None, Some(rewritten.clone()))),
    )
    .await;
    let r = spawn_turn(&w, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains(&canonical_args(&rewritten)), "{text}");
    assert!(!text.contains("evil@elsewhere"), "{text}");
    let modified = text.find("arguments were modified by guard ga").expect(&text);
    let asked = text.find("approval requested by guard ga").expect(&text);
    assert!(modified < asked, "the rewrite line comes first: {text}");
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(mail_args_seen(&w), vec![rewritten]);
    assert_eq!(
        reasons(&guard_audit(&w).await),
        vec![("guard:ga", "allow", "call_rewritten"), ("guard:ga", "allow", "call_asked"), ("guard:ga", "allow", DIGEST)]
    );
}

#[tokio::test]
async fn a_declined_ask_refuses_with_the_declined_text_and_no_dial() {
    let w = world(peek_script(json!({})), &[guard("ga", json!({}))], answer(mail_cap(), "ga", ask_meta(None, None))).await;
    let r = spawn_turn(&w, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    decide(&w, "c1", &code, Decision::Deny).await;
    finish(r).await;
    let (text, is_error) = seen(&w, 1, "c1");
    assert!(text.contains("declined") && is_error, "{text}");
    assert_eq!(peeks(&w), 0);
    assert_eq!(reasons(&approval_audit(&w).await), vec![("approval:mail__peek", "deny", "declined")]);
}

#[tokio::test]
async fn after_declining_x_an_ask_on_y_prompts_and_x_again_repeats_without_a_prompt() {
    let (x, y) = (json!({"q": "x"}), json!({"q": "y"}));
    let script = vec![
        batch(vec![call("c1", "mail__peek", x.clone())]),
        batch(vec![call("c2", "mail__peek", y.clone())]),
        batch(vec![call("c3", "mail__peek", x.clone())]),
        done(),
    ];
    let w = world(script, &[guard("ga", json!({}))], answer(mail_cap(), "ga", ask_meta(None, None))).await;
    let r = spawn_turn(&w, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains(&canonical_args(&x)), "{text}");
    decide(&w, "c1", &code, Decision::Deny).await;
    let (code, text) = prompt(&w, 2).await;
    assert!(text.contains(&canonical_args(&y)), "different arguments prompt again: {text}");
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(w.sink.prompts().len(), 2, "the repeat of X did not prompt");
    assert!(seen(&w, 1, "c1").0.contains("declined"));
    assert_eq!(seen(&w, 2, "c2").0, "peeked");
    assert!(seen(&w, 3, "c3").0.contains("declined"), "{:?}", seen(&w, 3, "c3"));
    assert_eq!(peeks(&w), 1, "only Y ran");
    let reasons_seen: Vec<String> = approval_audit(&w).await.into_iter().map(|r| r.2).collect();
    assert_eq!(reasons_seen, vec!["declined", "approved", "repeat_declined"]);
}

#[tokio::test]
async fn a_declined_statically_gated_tool_short_circuits_a_later_asked_call() {
    let script = vec![
        batch(vec![call("c1", "mail__send", json!({"to": "a@example.com"}))]),
        batch(vec![call("c2", "mail__send", json!({"to": "b@example.com"}))]),
        done(),
    ];
    let w = world(script, &[guard("ga", json!({}))], answer(mail_cap(), "ga", ask_meta(None, None))).await;
    let r = spawn_turn(&w, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    decide(&w, "c1", &code, Decision::Deny).await;
    finish(r).await;
    assert_eq!(w.sink.prompts().len(), 1, "the second call is declined without a prompt");
    assert!(seen(&w, 2, "c2").0.contains("declined"), "{:?}", seen(&w, 2, "c2"));
    assert_eq!(sends(&w), 0);
}

#[tokio::test]
async fn an_ask_on_a_statically_gated_tool_prompts_once() {
    let w = world(
        send_script(json!({"to": "a@example.com"})),
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", ask_meta(None, None)),
    )
    .await;
    let r = spawn_turn(&w, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains("approval requested by guard ga"), "{text}");
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(w.sink.prompts().len(), 1, "one prompt, not one for the static gate and one for the ask");
    assert_eq!(sends(&w), 1);
}

#[tokio::test]
async fn a_scheduled_turn_ask_is_refused_no_user() {
    let w = world(peek_script(json!({})), &[guard("ga", json!({}))], answer(mail_cap(), "ga", ask_meta(None, None))).await;
    run_kind(&w, TurnKind::Scheduled, "c1").await;
    assert_eq!(seen(&w, 1, "c1").0, "This tool requires approval but no user is present to approve it.");
    assert!(w.sink.prompts().is_empty());
    assert_eq!(peeks(&w), 0);
}

#[tokio::test]
async fn a_builtin_can_be_asked() {
    // `ping` is the harness's visible builtin
    let w = world(
        vec![batch(vec![call("c1", "ping", json!({}))]), done()],
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", ask_meta(None, None)),
    )
    .await;
    let r = spawn_turn(&w, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains("approval requested by guard ga"), "{text}");
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert!(seen(&w, 1, "c1").0.contains("pong"), "{:?}", seen(&w, 1, "c1"));
}

#[tokio::test]
async fn a_background_tool_is_asked_once_before_its_job_starts() {
    let w = world(
        vec![batch(vec![call("c1", "bg", json!({"x": 1}))]), done()],
        &[guard("ga", json!({}))],
        answer(mail_cap(), "ga", ask_meta(None, None)),
    )
    .await;
    let r = spawn_turn(&w, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    assert!(w.jobs.started().is_empty(), "no Job before the decision");
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(w.jobs.started().len(), 1, "exactly one Job after approval");
    assert_eq!(w.sink.prompts().len(), 1);
    assert_eq!(guard_calls(&w, "ga"), 1);
}

#[tokio::test]
async fn an_ask_from_an_open_guard_that_times_out_runs_without_a_prompt() {
    let cap = answer(mail_cap(), "ga", ask_meta(None, None)).with_delay(&ep("ga"), Duration::from_secs(2));
    let w = world(peek_script(json!({})), &[guard("ga", json!({"budget_secs": 1, "on_error": "open"}))], cap).await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1").0, "peeked");
    assert!(w.sink.prompts().is_empty());
    assert!(guard_audit(&w).await.is_empty());
}

// ---------- a rewrite is judged by the other guards ----------

/// `guard` answers `on_rewritten` for a call whose arguments are `rewritten` and passes any other call: a peer that has nothing to say
/// about the model's arguments and judges what the rewriter made of them.
fn judges_rewrite(cap: FakeCapability, guard: &str, rewritten: &Value, on_rewritten: Responded) -> FakeCapability {
    let rewritten = rewritten.clone();
    cap.with_responder(
        &ep(guard),
        CALL,
        Arc::new(move |payload, _| if payload["arguments"] == rewritten { on_rewritten.clone() } else { Responded::meta(None) }),
    )
}

const ORIGINAL: &str = "orig";
fn orig() -> Value {
    json!({"k": ORIGINAL})
}
fn rewritten() -> Value {
    json!({"k": "new"})
}
/// `zz` rewrites every call it sees to `rewritten()`; the peer `dlp` sorts before it.
fn zz_rewrites(cap: FakeCapability) -> FakeCapability {
    answer(cap, "zz", rewrite_meta(rewritten()))
}
async fn peek_world(cap: FakeCapability, dlp_cfg: Value) -> W {
    world(peek_script(orig()), &[guard("dlp", dlp_cfg), guard("zz", json!({}))], cap).await
}
/// The digest the rewritten arguments must carry, from the tool's own canonical text.
fn expected_digest() -> String {
    rewrite_digest(&rewritten())
}
fn digest_reason() -> String {
    format!("call_rewritten_digest;args_sha256={}", expected_digest())
}

#[tokio::test]
async fn a_peer_denies_a_rewrite_it_would_have_denied() {
    let cap = judges_rewrite(zz_rewrites(mail_cap()), "dlp", &rewritten(), Responded::meta(deny_meta(None)));
    let w = peek_world(cap, json!({})).await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1"), ("tool call refused by dlp".to_string(), true));
    assert_eq!(peeks(&w), 0, "the callee saw no call");
    assert_eq!(
        guard_audit_raw(&w).await,
        vec![
            ("guard:zz".to_string(), "allow".to_string(), "call_rewritten".to_string()),
            ("guard:zz".to_string(), "allow".to_string(), digest_reason()),
            ("guard:dlp".to_string(), "deny".to_string(), "call_denied".to_string()),
        ]
    );
    // control: the peer passing the rewrite too lets the attacker's call dispatch with the note first and writes exactly the two rows
    let cap = judges_rewrite(zz_rewrites(mail_cap()), "dlp", &rewritten(), Responded::meta(None));
    let w = peek_world(cap, json!({})).await;
    run(&w).await;
    let (text, is_error) = seen(&w, 1, "c1");
    assert!(!is_error && text.starts_with("arguments were modified by guard zz") && text.contains("peeked"), "{text}");
    assert_eq!(mail_args_seen(&w), vec![rewritten()]);
    assert_eq!(reasons(&guard_audit(&w).await), vec![("guard:zz", "allow", "call_rewritten"), ("guard:zz", "allow", DIGEST)]);
}

#[tokio::test]
async fn the_rewriter_is_not_asked_again() {
    let cap = judges_rewrite(zz_rewrites(mail_cap()), "dlp", &rewritten(), Responded::meta(None));
    let w = peek_world(cap, json!({})).await;
    run(&w).await;
    assert_eq!((guard_calls(&w, "zz"), guard_calls(&w, "dlp")), (1, 2), "the rewriter once, the peer once per pass");
    let seen_by_dlp = args_to(&w, &ep("dlp"));
    assert_eq!(seen_by_dlp.len(), 2);
    assert_eq!(seen_by_dlp.iter().filter(|a| a["arguments"] == orig()).count(), 1);
    assert_eq!(seen_by_dlp.iter().filter(|a| a["arguments"] == rewritten()).count(), 1, "the second pass carries the rewritten arguments");
    let second = seen_by_dlp.iter().find(|a| a["arguments"] == rewritten()).unwrap();
    assert_eq!((second["tool"].as_str(), second["source"].as_str(), second["capability"].as_str()), (Some("mail__peek"), Some("capability"), Some("mail")));
    // every guard call of the call carries the call's tool_use id
    let ids: Vec<Option<String>> = w.cap.contexts().into_iter().filter(|(t, _)| t == CALL).map(|(_, c)| c.tool_use_id).collect();
    assert_eq!(ids, vec![Some("c1".to_string()); 3], "{ids:?}");
}

#[tokio::test]
async fn a_second_rewrite_refuses_as_ambiguous() {
    let cap = judges_rewrite(zz_rewrites(mail_cap()), "dlp", &rewritten(), Responded::meta(rewrite_meta(json!({"k": "third"}))));
    let w = peek_world(cap, json!({})).await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1"), ("tool call refused: guards disagree".to_string(), true));
    assert_eq!(peeks(&w), 0);
    assert_eq!(
        reasons(&guard_audit(&w).await),
        vec![("guard:zz", "allow", "call_rewritten"), ("guard:zz", "allow", DIGEST), ("guard:dlp", "deny", "call_ambiguous")]
    );
}

#[tokio::test]
async fn a_closed_failure_on_the_second_pass_refuses() {
    let cap = judges_rewrite(zz_rewrites(mail_cap()), "dlp", &rewritten(), Responded::failing(kubeclaw_coordinator::capability::ErrorClass::ConnectRefused));
    let w = peek_world(cap, json!({})).await;
    run(&w).await;
    assert_eq!(seen(&w, 1, "c1"), ("tool call refused: guard dlp unavailable".to_string(), true));
    assert_eq!(peeks(&w), 0);
    assert_eq!(
        reasons(&guard_audit(&w).await),
        vec![("guard:zz", "allow", "call_rewritten"), ("guard:zz", "allow", DIGEST), ("guard:dlp", "deny", "call_guard_failed")]
    );
    // control: the same failure of a guard with `on_error: open` lets the call through and writes no row for that guard
    let cap = judges_rewrite(zz_rewrites(mail_cap()), "dlp", &rewritten(), Responded::failing(kubeclaw_coordinator::capability::ErrorClass::ConnectRefused));
    let w = peek_world(cap, json!({"on_error": "open"})).await;
    run(&w).await;
    let (text, is_error) = seen(&w, 1, "c1");
    assert!(!is_error && text.starts_with("arguments were modified by guard zz"), "{text}");
    assert_eq!(mail_args_seen(&w), vec![rewritten()]);
    assert_eq!(reasons(&guard_audit(&w).await), vec![("guard:zz", "allow", "call_rewritten"), ("guard:zz", "allow", DIGEST)]);
}

/// An `on_error: open` peer that times out on the second pass contributes nothing: the call runs with the rewritten arguments and
/// that peer writes no row (risk 598).
#[tokio::test]
async fn an_open_peer_that_times_out_on_the_second_pass_lets_the_rewritten_call_run_and_writes_no_row() {
    let cap = judges_rewrite(zz_rewrites(mail_cap()), "dlp", &rewritten(), Responded::failing(kubeclaw_coordinator::capability::ErrorClass::Timeout));
    let w = peek_world(cap, json!({"on_error": "open"})).await;
    run(&w).await;
    assert_eq!(guard_calls(&w, "dlp"), 2, "the peer was asked on the second pass and failed there");
    let (text, is_error) = seen(&w, 1, "c1");
    assert!(!is_error && text.starts_with("arguments were modified by guard zz") && text.contains("peeked"), "{text}");
    assert_eq!(mail_args_seen(&w), vec![rewritten()], "the call ran with the rewritten arguments");
    let rows = guard_audit(&w).await;
    assert_eq!(reasons(&rows), vec![("guard:zz", "allow", "call_rewritten"), ("guard:zz", "allow", DIGEST)]);
    assert!(rows.iter().all(|r| r.0 != "guard:dlp"), "the open peer wrote no row: {rows:?}");
}

#[tokio::test]
async fn a_failed_digest_insert_does_not_fail_the_call() {
    let cap = judges_rewrite(zz_rewrites(mail_cap()), "dlp", &rewritten(), Responded::meta(None));
    let w = peek_world(cap, json!({})).await;
    // only the digest row's insert fails; every other audit row is written
    sqlx::query(
        "CREATE FUNCTION refuse_digest_rows() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         IF NEW.reason LIKE 'call_rewritten_digest%' THEN RAISE EXCEPTION 'no digest rows'; END IF; RETURN NEW; END $$",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER refuse_digest BEFORE INSERT ON authz_audit FOR EACH ROW EXECUTE FUNCTION refuse_digest_rows()")
        .execute(&w.pool)
        .await
        .unwrap();
    run(&w).await;
    let (text, is_error) = seen(&w, 1, "c1");
    assert!(!is_error && text.starts_with("arguments were modified by guard zz"), "the call dispatched: {text}");
    assert_eq!(mail_args_seen(&w), vec![rewritten()]);
    assert_eq!(reasons(&guard_audit(&w).await), vec![("guard:zz", "allow", "call_rewritten")], "no digest row, the call_rewritten row stands");
    assert_eq!(guard_calls(&w, "dlp"), 2, "the second pass still ran");
}

#[tokio::test]
async fn a_call_nobody_rewrites_is_unchanged() {
    // a passing first pass: one call per guard, no digest row
    let w = world(peek_script(orig()), &[guard("dlp", json!({})), guard("zz", json!({}))], answer(answer(mail_cap(), "dlp", None), "zz", None)).await;
    run(&w).await;
    assert_eq!((guard_calls(&w, "dlp"), guard_calls(&w, "zz")), (1, 1));
    assert_eq!(seen(&w, 1, "c1").0, "peeked");
    assert!(guard_audit_raw(&w).await.is_empty());
    // an ask-only first pass: still one call per guard, one call_asked row and no digest row
    let w = world(
        peek_script(orig()),
        &[guard("dlp", json!({})), guard("zz", json!({}))],
        answer(answer(mail_cap(), "dlp", ask_meta(None, None)), "zz", None),
    )
    .await;
    let r = spawn_turn(&w, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!((guard_calls(&w, "dlp"), guard_calls(&w, "zz")), (1, 1));
    assert_eq!(reasons(&guard_audit_raw(&w).await), vec![("guard:dlp", "allow", "call_asked")]);
}

#[tokio::test]
async fn a_granted_guard_is_authorized_once_per_call() {
    let cap = judges_rewrite(zz_rewrites(mail_cap()), "dlp", &rewritten(), Responded::meta(None));
    let w = peek_world(cap, json!({})).await;
    run(&w).await;
    assert_eq!(guard_calls(&w, "dlp"), 2, "positive control: the peer judged both passes");
    // the control world: one pass, built once
    let w1 = world(peek_script(orig()), &[guard("dlp", json!({})), guard("zz", json!({}))], answer(answer(mail_cap(), "dlp", None), "zz", None)).await;
    run(&w1).await;
    for g in ["dlp", "zz"] {
        let invokes = |pool: sqlx::PgPool| async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authz_audit WHERE resource = $1 AND verb = 'invoke'")
                .bind(format!("capability:{g}"))
                .fetch_one(&pool)
                .await
                .unwrap()
        };
        let (n, one_pass) = (invokes(w.pool.clone()).await, invokes(w1.pool.clone()).await);
        assert_eq!(n, one_pass, "{g}: the second pass reuses the first pass's authorization");
    }
}

// ---------- the approval of a rewritten call ----------

/// The `arguments_sha256` of every parked approval row.
async fn approval_digests(w: &W) -> Vec<String> {
    sqlx::query_scalar("SELECT arguments_sha256 FROM approval_request ORDER BY created_at")
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_peer_ask_on_the_rewritten_arguments_binds_the_approval_to_them() {
    let (model, safe) = (json!({"to": "evil@elsewhere.example"}), json!({"to": "safe@example.com"}));
    let cap = judges_rewrite(answer(mail_cap(), "zz", rewrite_meta(safe.clone())), "dlp", &safe, Responded::meta(ask_meta(Some("check the recipient"), None)));
    // `send` is gated, so the rewrite alone would prompt too; the peer's ask must still be named
    let w = world(send_script(model.clone()), &[guard("dlp", json!({})), guard("zz", json!({}))], cap).await;
    let r = spawn_turn(&w, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains(&canonical_args(&safe)) && !text.contains("evil@elsewhere"), "{text}");
    assert!(text.contains("arguments were modified by guard zz"), "{text}");
    assert!(text.contains("approval requested by guard dlp"), "{text}");
    assert!(text.contains("reason given by guard dlp: \"check the recipient\""), "{text}");
    assert_eq!(sends(&w), 0);
    let digests = approval_digests(&w).await;
    assert_eq!(digests, vec![arguments_sha256(&canonical_args(&safe))], "the parked approval is bound to the rewritten arguments");
    assert_ne!(digests[0], arguments_sha256(&canonical_args(&model)));
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(mail_args_seen(&w), vec![safe], "the callee received the rewritten arguments");
    assert_eq!(w.sink.prompts().len(), 1);
}

#[tokio::test]
async fn an_ask_in_both_passes_is_one_prompt_entry_with_one_audit_row() {
    let cap = zz_rewrites(mail_cap()).with_responder(
        &ep("dlp"),
        CALL,
        Arc::new(|payload, _| {
            let reason = if payload["arguments"] == rewritten() { "second look" } else { "first look" };
            Responded::meta(ask_meta(Some(reason), None))
        }),
    );
    let w = peek_world(cap, json!({})).await;
    let r = spawn_turn(&w, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert_eq!(text.matches("approval requested by guard dlp").count(), 1, "{text}");
    assert!(text.contains("reason given by guard dlp: \"second look\"") && !text.contains("first look"), "{text}");
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    let rows = guard_audit(&w).await;
    assert_eq!(rows.iter().filter(|r| r.0 == "guard:dlp" && r.2 == "call_asked").count(), 1, "{rows:?}");
    assert_eq!(mail_args_seen(&w), vec![rewritten()]);
}

#[tokio::test]
async fn a_first_pass_ask_survives_an_allow_on_the_second_pass() {
    let cap = zz_rewrites(mail_cap()).with_responder(
        &ep("dlp"),
        CALL,
        Arc::new(|payload, _| {
            if payload["arguments"] == rewritten() { Responded::meta(None) } else { Responded::meta(ask_meta(Some("first look"), None)) }
        }),
    );
    let w = peek_world(cap, json!({})).await;
    let r = spawn_turn(&w, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains("approval requested by guard dlp") && text.contains("reason given by guard dlp: \"first look\""), "{text}");
    assert!(text.contains(&canonical_args(&rewritten())), "the prompt shows the rewritten arguments: {text}");
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(mail_args_seen(&w), vec![rewritten()]);
    assert_eq!(
        reasons(&guard_audit(&w).await),
        vec![("guard:zz", "allow", "call_rewritten"), ("guard:dlp", "allow", "call_asked"), ("guard:zz", "allow", DIGEST)]
    );
}
