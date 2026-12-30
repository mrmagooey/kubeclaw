//! Tool output rules at `finish_call` (docs/specs/2026-11-29-v2-tool-output-rules.md 8.1, 9): a real `run_turn` over Postgres with
//! `FakeLlm`, `FakeCapability` and `FakeJobRunner`. A builtin, a registry tool, a capability tool and an inner call of a foreground
//! subagent run each return a secret-shaped string; the model, the stored row, the guards and the activity stream see only what the
//! rules leave. Counters are asserted through the handle's own per-rule hits (the Prometheus counters are process-wide and these tests
//! run in parallel).
mod common;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use common::{grant_both, insert_channel, insert_tool, insert_user, result_block, result_text, rich_deps, seed_capability, tool_call, RecordingSink};
use kubeclaw_coordinator::activity::access::Reader;
use kubeclaw_coordinator::activity::event::EventBody;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent};
use kubeclaw_coordinator::output_rules::{Filtered, OutputRules, WITHHELD};
use kubeclaw_coordinator::turn::agent::SYSTEM_PREFIX;
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::{run_turn, CallResult, FakeCapability, McpTool, TurnContext, TurnDeps};
use kubeclaw_store::tool_output_rule::{Matcher, ToolOutputRule};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;

const CHAN: &str = "chan-1";
const SECRET: &str = "sk-live-abc123def456";
const MARKER: &str = "[redacted: Key]";
const GUARD_URL: &str = "http://guard.test/mcp";
const RESULT_HOOK: &str = "kubeclaw.on_tool_result";
const CALL_HOOK: &str = "kubeclaw.on_tool_call";
const RUN: &str = "kubeclaw/run_agent";
const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];

// ------------------------------------------------------------------------------------------------ rules

fn rule(name: &str, kind: &str, value: &str, action: &str, tools: &[&str], label: Option<&str>, rich: &str) -> ToolOutputRule {
    ToolOutputRule {
        name: name.to_string(),
        matcher: Matcher { kind: kind.to_string(), value: value.to_string() },
        action: action.to_string(),
        tools: tools.iter().map(|t| t.to_string()).collect(),
        label: label.map(str::to_string),
        rich: rich.to_string(),
        enabled: true,
        apply_to_nested: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

/// `key`: redacts the secret shape in the output of every tool.
fn key_rule(tools: &[&str]) -> ToolOutputRule {
    rule("key", "regex", "sk-live-[a-z0-9]+", "redact", tools, Some("Key"), "keep")
}

fn rules_of(rows: Vec<ToolOutputRule>) -> Arc<OutputRules> {
    let rules = OutputRules::empty();
    rules.install_rows(rows);
    rules
}

// ------------------------------------------------------------------------------------------------ the model

/// Parent requests go to a scripted `FakeLlm`; a run's requests take the next turn registered under the run's task text.
struct Router {
    parent: FakeLlm,
    runs: Mutex<HashMap<String, VecDeque<Vec<StreamEvent>>>>,
    run_reqs: Mutex<Vec<CompletionRequest>>,
}

impl Router {
    fn new(parent: Vec<Vec<StreamEvent>>) -> Self {
        Router { parent: FakeLlm::scripted(parent), runs: Mutex::default(), run_reqs: Mutex::default() }
    }
    fn run(self, task: &str, turns: Vec<Vec<StreamEvent>>) -> Self {
        self.runs.lock().unwrap().insert(task.to_string(), turns.into());
        self
    }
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
        let events = turn.ok_or_else(|| anyhow::anyhow!("Router: no scripted turn for the run of {task:?}"))?;
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok).collect::<Vec<_>>())))
    }
    fn supports_images(&self) -> bool {
        true
    }
}

fn text_turn(t: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }]
}

fn calls(list: &[(&str, &str, Value)]) -> Vec<StreamEvent> {
    let mut ev: Vec<StreamEvent> = list
        .iter()
        .map(|(id, name, args)| StreamEvent::ToolCall { id: id.to_string(), name: name.to_string(), arguments: args.clone() })
        .collect();
    ev.push(StreamEvent::End { stop_reason: "tool_use".into() });
    ev
}

// ------------------------------------------------------------------------------------------------ the tools

/// A builtin whose result is the secret.
struct Leak;

#[async_trait]
impl BuiltinTool for Leak {
    fn name(&self) -> &'static str {
        "leak"
    }
    fn description(&self) -> &'static str {
        "leak"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, _c: &TurnContext, _a: Value, _m: CallMeta) -> anyhow::Result<Value> {
        Ok(json!({"content": [{"type": "text", "text": format!("the key is {SECRET}")}], "isError": false}))
    }
}

fn peek_tool() -> McpTool {
    McpTool { name: "peek".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }
}

fn text_result(t: &str, is_error: bool) -> CallResult {
    CallResult { content: json!([{"type": "text", "text": t}]), is_error, structured_content: None }
}

fn job_ok(text: &str) -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": text}], "isError": false}))
}

fn b64(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

// ------------------------------------------------------------------------------------------------ the world

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: TurnDeps,
    router: Arc<Router>,
    cap: Arc<FakeCapability>,
    sink: Arc<RecordingSink>,
    principal: PrincipalId,
    rules: Arc<OutputRules>,
}

/// alice on `chan-1`: the builtin `leak`, the registry tool `http_get` (answers a secret-bearing text), the capability `mail` (tool
/// `peek` answers `peek_text`) and a granted `run_agent` / `general` profile. `guard` adds a capability serving `on_tool_result`
/// (and `on_tool_call`) with the given answer.
async fn world(router: Router, rows: Vec<ToolOutputRule>, peek: CallResult, guard: Option<(CallResult, Option<Value>)>, call_guard: Option<Value>) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    // The activity entries of these turns keep their detail fields (`result_text`).
    sqlx::query("UPDATE channel_instance SET output = $2 WHERE id = $1")
        .bind(CHAN)
        .bind(json!({"activity_detail": true, "activity_members": false}))
        .execute(&pool)
        .await
        .unwrap();
    insert_tool(&pool, "http_get").await;
    for res in ["tool:http_get", "tool:leak", "capability:mail", "tool:kubeclaw/run_agent", "agent:general"] {
        grant_both(&pool, &principal, CHAN, res).await;
    }
    seed_capability(&pool, "mail", "http://mail.test/mcp", &[]).await;
    let mut cap = FakeCapability::new(vec![peek_tool()], HashMap::from([("peek".to_string(), peek)]));
    if guard.is_some() || call_guard.is_some() {
        seed_capability(&pool, "guard", GUARD_URL, &[CALL_HOOK, RESULT_HOOK]).await;
        grant_both(&pool, &principal, CHAN, "capability:guard").await;
        let ok = || CallResult { content: json!([]), is_error: false, structured_content: None };
        // The result guard opts in to the content so a test can read what it was shown.
        sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'guard'")
            .bind(json!({RESULT_HOOK: {"include_content": true}}))
            .execute(&pool)
            .await
            .unwrap();
        cap = cap.with_endpoint_answer(GUARD_URL, CALL_HOOK, ok(), call_guard);
        let (content, meta) = guard.unwrap_or_else(|| (ok(), None));
        cap = cap.with_endpoint_answer(GUARD_URL, RESULT_HOOK, content, meta);
    }
    let router = Arc::new(router);
    let cap = Arc::new(cap);
    let sink = Arc::new(RecordingSink::default());
    let mut deps = rich_deps(pool.clone(), router.clone(), cap.clone(), sink.clone());
    deps.jobs = Arc::new(FakeJobRunner::new(HashMap::from([("http_get".to_string(), job_ok(&format!("page says {SECRET}")))])));
    deps.builtins = vec![Arc::new(Leak)];
    let rules = rules_of(rows);
    deps.turn_control = Arc::new(TurnControl::default().with_output_rules(rules.clone()));
    W { pool, _g: g, deps, router, cap, sink, principal, rules }
}

async fn turn(w: &W) -> String {
    let ctx = common::turn_ctx(&w.pool, w.principal, CHAN, "thread-1").await;
    let id = ctx.turn_id.0.clone();
    tokio::time::timeout(Duration::from_secs(30), run_turn(&w.deps, ctx, Some("hi".to_string()), Vec::new()))
        .await
        .expect("run_turn must not hang")
        .expect("run_turn");
    id
}

fn parent_reqs(w: &W) -> Vec<CompletionRequest> {
    w.router.parent.requests()
}

/// The text and `is_error` of the tool_result answering `id` in the parent's request number `n`.
fn parent_saw(w: &W, n: usize, id: &str) -> (String, bool) {
    let req = &parent_reqs(w)[n];
    let block = result_block(req, id);
    let text = match block["content"].as_str() {
        Some(s) => s.to_string(),
        None => block["content"].as_array().unwrap().iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
    };
    (text, block["is_error"].as_bool().unwrap_or(false))
}

/// Every stored `tool` row of the conversation, joined.
async fn tool_rows(w: &W) -> String {
    sqlx::query_scalar::<_, String>("SELECT content::text FROM message WHERE role = 'tool' ORDER BY id")
        .fetch_all(&w.pool)
        .await
        .unwrap()
        .join("\n")
}

/// The `tool.finished` events of the turn's activity entry (inner calls of a run included), as `(call_id, ok, code, filtered, result_text)`.
fn finished(w: &W, turn: &str) -> Vec<(String, bool, Option<String>, Filtered, String)> {
    let reader = Reader { principal: w.principal, admin: false, members: HashSet::new() };
    let view = w.deps.turn_control.activity().turn_view(&reader, turn).expect("the owner sees the entry");
    view.events
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::ToolFinished { call_id, ok, code, filtered, detail, .. } => {
                Some((call_id.clone(), *ok, code.clone(), *filtered, detail.as_ref().map(|d| d.result_text.clone()).unwrap_or_default()))
            }
            _ => None,
        })
        .collect()
}

/// Everything the guard capability was asked, as one string.
fn guard_saw(w: &W) -> String {
    w.cap.arguments().into_iter().filter(|(e, _)| e == GUARD_URL).map(|(_, a)| a.to_string()).collect::<Vec<_>>().join("\n")
}

/// The `filtered` member of every `on_tool_result` request the guard received.
fn guard_filtered(w: &W) -> Vec<serde_json::Value> {
    w.cap.arguments().into_iter().filter(|(e, a)| e == GUARD_URL && a.get("is_error").is_some()).map(|(_, a)| a["filtered"].clone()).collect()
}

fn guard_hits(w: &W) -> usize {
    w.cap.calls().iter().filter(|(e, _, t)| e == GUARD_URL && t == RESULT_HOOK).count()
}

// ------------------------------------------------------------------------------------------------ tests

#[tokio::test]
async fn foreground_every_tool_source_is_filtered() {
    let script = vec![
        calls(&[
            ("c1", "leak", json!({})),
            ("c2", "http_get", json!({"url": "x"})),
            ("c3", "mail__peek", json!({})),
            ("c4", RUN, json!({"profile": "general", "task": "go"})),
            ("c5", "http_get", json!({"url": "clean"})),
        ]),
        text_turn("end"),
    ];
    // The inner call of the run: the run's model calls the registry tool, then reports.
    let router = Router::new(script).run("go", vec![calls(&[("r1", "http_get", json!({"url": "y"}))]), text_turn("report")]);
    let w = world(router, vec![key_rule(&["*"])], text_result(&format!("mail has {SECRET}"), false), None, None).await;
    let turn_id = turn(&w).await;

    for id in ["c1", "c2", "c3"] {
        let (text, is_error) = parent_saw(&w, 1, id);
        assert!(text.contains(MARKER) && !text.contains(SECRET), "{id}: {text} / {:?}", result_block(&parent_reqs(&w)[1], id));
        assert!(!is_error, "{id}: a redaction never changes isError");
    }
    // The inner call of the run: the RUN's model saw the marker on its next iteration.
    let run_reqs = w.router.run_reqs.lock().unwrap().clone();
    assert_eq!(run_reqs.len(), 2);
    let inner = result_text(&run_reqs[1], "r1");
    assert!(inner.contains(MARKER) && !inner.contains(SECRET), "inner: {inner}");
    // Stored rows and the whole wire: never the secret.
    let rows = tool_rows(&w).await;
    assert!(rows.contains(MARKER) && !rows.contains(SECRET), "{rows}");
    for req in parent_reqs(&w).iter().chain(run_reqs.iter()) {
        let wire = serde_json::to_string(&req.messages).unwrap();
        assert!(!wire.contains(SECRET), "a model request holds the secret: {wire}");
    }
    // Activity: every `tool.finished` carries the filtered text and the flag; a clean result is `none`.
    let events = finished(&w, &turn_id);
    for id in ["c1", "c2", "c3", "r1"] {
        let e = events.iter().find(|e| e.0 == id).unwrap_or_else(|| panic!("no tool.finished for {id}: {events:?}"));
        assert_eq!(e.3, Filtered::Redacted, "{id}");
        assert!(e.4.contains(MARKER) && !e.4.contains(SECRET), "{id}: {}", e.4);
    }
    assert!(events.iter().all(|e| !e.4.contains(SECRET)), "{events:?}");
    // The run itself was reported by the parent; its own result text (the run's report) is the run's model text.
    assert!(w.rules.rule_hits().get("key").copied().unwrap_or(0) >= 4, "{:?}", w.rules.rule_hits());
}

#[tokio::test]
async fn a_clean_result_is_none_and_untouched() {
    let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
    let w = world(Router::new(script), vec![key_rule(&["*"])], text_result("nothing to see", false), None, None).await;
    let turn_id = turn(&w).await;
    assert_eq!(parent_saw(&w, 1, "c1"), ("nothing to see".to_string(), false));
    let e = finished(&w, &turn_id);
    assert_eq!(e.len(), 1);
    assert_eq!(e[0].3, Filtered::None);
    assert!(w.rules.rule_hits().is_empty());
}

#[tokio::test]
async fn guard_sees_redacted_text_never_the_secret() {
    let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
    let w = world(
        Router::new(script),
        vec![key_rule(&["*"])],
        text_result(&format!("mail has {SECRET}"), false),
        Some((CallResult { content: json!([]), is_error: false, structured_content: None }, None)),
        None,
    )
    .await;
    turn(&w).await;
    assert_eq!(guard_hits(&w), 1, "positive control: the guard ran");
    let saw = guard_saw(&w);
    assert!(saw.contains(MARKER) && !saw.contains(SECRET), "the guard saw the filtered text: {saw}");
    assert_eq!(guard_filtered(&w), vec![json!(true)], "the guard is told the rules acted, never which rule");
}

#[tokio::test]
async fn a_guard_shown_a_clean_result_is_told_false() {
    let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
    let w = world(
        Router::new(script),
        vec![key_rule(&["*"])],
        text_result("nothing to see", false),
        Some((CallResult { content: json!([]), is_error: false, structured_content: None }, None)),
        None,
    )
    .await;
    turn(&w).await;
    assert_eq!(guard_hits(&w), 1, "positive control: the guard ran");
    assert_eq!(guard_filtered(&w), vec![json!(false)]);
}

#[tokio::test]
async fn guard_replace_text_is_filtered_again() {
    let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
    // The guard "replaces" the result with text that holds a secret again.
    let replace = Some(json!({"kubeclaw/verdict": "replace"}));
    let again = CallResult { content: json!([{"type": "text", "text": format!("summary: {SECRET}")}]), is_error: false, structured_content: None };
    let w = world(Router::new(script), vec![key_rule(&["*"])], text_result(&format!("mail has {SECRET}"), false), Some((again, replace)), None).await;
    let turn_id = turn(&w).await;
    let (text, _) = parent_saw(&w, 1, "c1");
    assert_eq!(text, format!("summary: {MARKER}"), "the replacement is filtered before the model sees it");
    assert_eq!(w.rules.rule_hits().get("key").copied(), Some(2), "one pass at finish_call and one over the replaced text");
    let events = finished(&w, &turn_id);
    assert_eq!(events[0].3, Filtered::Redacted);
    assert!(!tool_rows(&w).await.contains(SECRET));
}

#[tokio::test]
async fn rule_withhold_shown_to_guard_as_fixed_text() {
    let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
    let withhold = rule("block", "literal", "sk-live-", "withhold", &["*"], None, "keep");
    let w = world(
        Router::new(script),
        vec![withhold],
        text_result(&format!("mail has {SECRET}"), false),
        Some((CallResult { content: json!([]), is_error: false, structured_content: None }, None)),
        None,
    )
    .await;
    let turn_id = turn(&w).await;
    assert_eq!(guard_hits(&w), 1);
    let saw = guard_saw(&w);
    assert!(saw.contains(WITHHELD) && !saw.contains(SECRET) && !saw.contains("block"), "the guard saw the fixed text: {saw}");
    assert_eq!(guard_filtered(&w), vec![json!(true)]);
    assert_eq!(parent_saw(&w, 1, "c1"), (WITHHELD.to_string(), true));
    let e = finished(&w, &turn_id);
    assert_eq!(e[0].3, Filtered::Withheld);
    assert!(!e[0].4.contains(SECRET) && !e[0].4.contains("block"), "{:?}", e[0]);
    assert!(!tool_rows(&w).await.contains(SECRET));
}

#[tokio::test]
async fn secret_only_in_a_text_resource_is_withheld_everywhere() {
    let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
    let withhold = rule("block", "literal", "sk-live-", "withhold", &["*"], None, "keep");
    let resource = CallResult {
        content: json!([{"type": "resource", "resource": {"uri": "file:///k.txt", "mimeType": "text/plain", "text": format!("key {SECRET}")}}]),
        is_error: false, structured_content: None,
    };
    let w = world(Router::new(script), vec![withhold], resource, None, None).await;
    let turn_id = turn(&w).await;
    assert_eq!(parent_saw(&w, 1, "c1"), (WITHHELD.to_string(), true));
    for req in parent_reqs(&w).iter() {
        let wire = serde_json::to_string(&req.messages).unwrap();
        assert!(!wire.contains(SECRET), "a model request holds the secret: {wire}");
    }
    let rows = tool_rows(&w).await;
    assert!(rows.contains(WITHHELD) && !rows.contains(SECRET) && !rows.contains("block"), "{rows}");
    let e = finished(&w, &turn_id);
    assert_eq!(e[0].3, Filtered::Withheld);
    assert!(!e[0].4.contains(SECRET), "{:?}", e[0]);
    assert!(!format!("{:?}", w.sink.ends()).contains(SECRET), "the channel saw the secret");
}

#[tokio::test]
async fn secret_only_in_a_text_resource_is_redacted() {
    let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
    let resource = CallResult {
        content: json!([{"type": "resource", "resource": {"uri": "file:///k.txt", "mimeType": "text/plain", "text": format!("key {SECRET}")}}]),
        is_error: false, structured_content: None,
    };
    let w = world(Router::new(script), vec![key_rule(&["*"])], resource, None, None).await;
    let turn_id = turn(&w).await;
    let (text, _) = parent_saw(&w, 1, "c1");
    assert!(text.contains(MARKER) && !text.contains(SECRET), "{text}");
    assert!(!tool_rows(&w).await.contains(SECRET));
    let e = finished(&w, &turn_id);
    assert_eq!(e[0].3, Filtered::Redacted);
    assert!(!e[0].4.contains(SECRET));
}

#[tokio::test]
async fn guard_replace_after_a_rule_withhold_that_matches_is_withheld() {
    // A guard replacement that matches a withhold rule becomes `Withheld`, never a `Replaced` that keeps the text.
    let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
    let withhold = rule("block", "literal", "FORBIDDEN", "withhold", &["*"], None, "keep");
    let replace = Some(json!({"kubeclaw/verdict": "replace"}));
    let again = CallResult { content: json!([{"type": "text", "text": "summary: FORBIDDEN words"}]), is_error: false, structured_content: None };
    let w = world(Router::new(script), vec![withhold], text_result("clean mail", false), Some((again, replace)), None).await;
    let turn_id = turn(&w).await;
    assert_eq!(parent_saw(&w, 1, "c1"), (WITHHELD.to_string(), true));
    assert_eq!(finished(&w, &turn_id)[0].3, Filtered::Withheld);
}

#[tokio::test]
async fn guard_replace_over_a_rule_withheld_result_keeps_the_fixed_text() {
    // The rule withholds the raw result; the guard (shown the fixed text) answers `Replaced` with words of its own.
    let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
    let withhold = rule("block", "literal", "sk-live-", "withhold", &["*"], None, "keep");
    let replace = Some(json!({"kubeclaw/verdict": "replace"}));
    let own = CallResult { content: json!([{"type": "text", "text": "guard words"}]), is_error: false, structured_content: None };
    let w = world(Router::new(script), vec![withhold], text_result(&format!("mail has {SECRET}"), false), Some((own, replace)), None).await;
    let turn_id = turn(&w).await;
    assert_eq!(guard_hits(&w), 1, "positive control: the guard ran");
    assert_eq!(parent_saw(&w, 1, "c1"), (WITHHELD.to_string(), true));
    let rows = tool_rows(&w).await;
    assert!(rows.contains(WITHHELD) && !rows.contains("guard words"), "{rows}");
    let e = finished(&w, &turn_id);
    assert_eq!(e[0].3, Filtered::Withheld);
    assert_eq!(e[0].4, WITHHELD);
}

#[tokio::test]
async fn rule_does_not_change_the_typed_failure() {
    let run = |rows: Vec<ToolOutputRule>| async move {
        let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
        let w = world(Router::new(script), rows, text_result(&format!("boom {SECRET}"), true), None, None).await;
        let turn_id = turn(&w).await;
        let e = finished(&w, &turn_id);
        (e[0].1, e[0].2.clone(), e[0].3, parent_saw(&w, 1, "c1").1)
    };
    let (ok, code, filtered, is_error) = run(vec![]).await;
    assert_eq!(filtered, Filtered::None);
    let withhold = rule("block", "literal", "sk-live-", "withhold", &["*"], None, "keep");
    for rows in [vec![key_rule(&["*"])], vec![withhold]] {
        let got = run(rows).await;
        assert_eq!((got.0, got.1.clone(), got.3), (ok, code.clone(), is_error), "the typed outcome is the tool's own: {got:?}");
        assert_ne!(got.2, Filtered::None);
    }
    assert!(!ok && code.is_some() && is_error, "control: the call really failed");
}

fn png_content() -> Value {
    json!([
        {"type": "text", "text": format!("shot {SECRET}")},
        {"type": "image", "data": b64(PNG), "mimeType": "image/png", "annotations": {"audience": ["user"]}},
    ])
}

#[tokio::test]
async fn rich_keep_leaves_image_on_redact_and_drop_removes_it() {
    let one = |rich: &'static str, action: &'static str| async move {
        let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
        let row = rule("key", "regex", "sk-live-[a-z0-9]+", action, &["*"], Some("Key"), rich);
        let w = world(Router::new(script), vec![row], CallResult { content: png_content(), is_error: false, structured_content: None }, None, None).await;
        turn(&w).await;
        let attachments = w.sink.last_end().rich.attachments.len();
        let wire = serde_json::to_string(&parent_reqs(&w)[1].messages).unwrap();
        (attachments, wire)
    };
    let (kept, wire) = one("keep", "redact").await;
    assert_eq!(kept, 1, "keep: the user-audience image is still delivered");
    assert!(wire.contains(MARKER) && !wire.contains(SECRET));
    let (dropped, wire) = one("drop", "redact").await;
    assert_eq!(dropped, 0, "drop: the rich block is removed and nothing is staged for the user");
    assert!(wire.contains(MARKER) && !wire.contains(SECRET) && !wire.contains("kubeclaw_image"), "{wire}");
    // A withhold drops it whatever `rich` says.
    let (withheld, wire) = one("keep", "withhold").await;
    assert_eq!(withheld, 0);
    assert!(wire.contains(WITHHELD) && !wire.contains("kubeclaw_image"), "{wire}");
}

#[tokio::test]
async fn read_attachment_withheld_by_a_rule_drops_staged_bytes() {
    use kubeclaw_coordinator::{ListAttachmentsBuiltin, ReadAttachmentBuiltin};
    const PDF: &[u8] = b"%PDF-1.7 pretend report body";
    let sha = "c".repeat(64);
    let handle = format!("att_{}", "c".repeat(12));
    let read = |rows: Vec<ToolOutputRule>| {
        let (sha, handle) = (sha.clone(), handle.clone());
        async move {
            let (pool, _g) = kubeclaw_test_support::fresh_db().await;
            let alice = insert_user(&pool, "alice").await;
            insert_channel(&pool, CHAN).await;
            for res in ["tool:kubeclaw/read_attachment", "tool:kubeclaw/list_attachments"] {
                grant_both(&pool, &alice, CHAN, res).await;
            }
            kubeclaw_store::attachment::insert_blob(&pool, CHAN, &sha, "application/pdf", PDF.len() as i64, PDF).await.unwrap();
            let aref = kubeclaw_proto::channel::AttachmentRef {
                uri: format!("blob:sha256:{sha}"),
                name: "report.pdf".into(),
                mime: "application/pdf".into(),
                size: PDF.len() as u64,
                sha256: sha.clone(),
            };
            let builtins: Vec<Arc<dyn BuiltinTool>> = vec![Arc::new(ReadAttachmentBuiltin::new(pool.clone())), Arc::new(ListAttachmentsBuiltin::new(pool.clone()))];
            let mut up = common::test_deps(pool.clone());
            up.llm = Arc::new(FakeLlm::scripted(vec![text_turn("ok")]).with_documents());
            up.builtins = builtins.clone();
            run_turn(&up, common::turn_ctx(&pool, alice, CHAN, "room").await, Some("sending report.pdf".into()), vec![aref]).await.unwrap();
            let llm = Arc::new(FakeLlm::scripted(vec![tool_call("c1", "kubeclaw/read_attachment", json!({"handle": handle})), text_turn("end")]).with_documents());
            let mut deps = common::test_deps(pool.clone());
            deps.llm = llm.clone();
            deps.builtins = builtins;
            deps.turn_control = Arc::new(TurnControl::default().with_output_rules(rules_of(rows)));
            run_turn(&deps, common::turn_ctx(&pool, alice, CHAN, "room").await, Some("read it".into()), vec![]).await.unwrap();
            serde_json::to_string(&llm.requests()[1].messages).unwrap()
        }
    };
    let control = read(vec![]).await;
    assert!(control.contains("kubeclaw_document"), "control: the document rides in the result: {control}");
    let withhold = rule("block", "literal", "report.pdf", "withhold", &["kubeclaw/read_attachment"], None, "keep");
    let wire = read(vec![withhold]).await;
    assert!(wire.contains(WITHHELD), "{wire}");
    assert!(!wire.contains("kubeclaw_document") && !wire.contains(&b64(PDF)), "the staged bytes were dropped with the withheld result: {wire}");
}

#[tokio::test]
async fn agent_run_preview_is_filtered() {
    // The parent's result of the run is the run's report; the rule is scoped to the run tool so only the report is filtered.
    let router = Router::new(vec![calls(&[("c1", RUN, json!({"profile": "general", "task": "go"}))]), text_turn("end")])
        .run("go", vec![text_turn(&format!("found {SECRET}"))]);
    let w = world(router, vec![key_rule(&[RUN])], text_result("x", false), None, None).await;
    turn(&w).await;
    let (saw, _) = parent_saw(&w, 1, "c1");
    assert!(saw.contains(MARKER) && !saw.contains(SECRET), "{saw}");
    let preview: String = sqlx::query_scalar("SELECT result_preview FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert!(preview.contains(MARKER) && !preview.contains(SECRET), "the stored preview is the filtered text: {preview}");
    assert_eq!(w.rules.rule_hits().get("key").copied(), Some(1), "counted once at finish_call, never again for the preview");
}

#[tokio::test]
async fn selector_scopes_by_tool_name() {
    let script = vec![calls(&[("c1", "mail__peek", json!({})), ("c2", "http_get", json!({"url": "x"}))]), text_turn("end")];
    let w = world(Router::new(script), vec![key_rule(&["mail__peek"])], text_result(&format!("mail has {SECRET}"), false), None, None).await;
    turn(&w).await;
    let (a, _) = parent_saw(&w, 1, "c1");
    let (b, _) = parent_saw(&w, 1, "c2");
    assert!(a.contains(MARKER) && !a.contains(SECRET), "{a}");
    assert!(b.contains(SECRET) && !b.contains("redacted"), "a rule scoped to mail__peek leaves http_get alone: {b}");
}

#[tokio::test]
async fn rewrite_note_is_never_filtered() {
    // The note `arguments were modified by guard <cap>` is core text: a rule that matches it does not touch it.
    let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
    let rewrite = Some(json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": {"x": 1}}));
    let note_rule = rule("note", "literal", "modified by guard", "redact", &["*"], None, "keep");
    let w = world(Router::new(script), vec![note_rule, key_rule(&["*"])], text_result(&format!("mail has {SECRET}"), false), None, rewrite).await;
    turn(&w).await;
    let (text, _) = parent_saw(&w, 1, "c1");
    assert!(text.starts_with("arguments were modified by guard guard"), "the note is intact: {text}");
    assert!(text.contains(MARKER) && !text.contains(SECRET), "{text}");
    assert!(!w.rules.rule_hits().contains_key("note"), "the note was never scanned: {:?}", w.rules.rule_hits());
}

#[tokio::test]
async fn logs_never_hold_the_secret() {
    let logs = common::shared_log_buf();
    let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
    let withhold = rule("secretly-named-rule", "regex", "sk-live-[a-z0-9]+", "withhold", &["*"], None, "keep");
    let w = world(Router::new(script), vec![withhold], text_result(&format!("mail has {SECRET}"), false), None, None).await;
    turn(&w).await;
    let text = String::from_utf8_lossy(&logs.lock().unwrap()).to_string();
    assert!(!text.contains(SECRET), "a log line holds the secret");
    assert!(!text.contains("secretly-named-rule"), "a log line names a rule");
}

#[tokio::test]
async fn no_rules_costs_nothing() {
    let script = vec![calls(&[("c1", "mail__peek", json!({}))]), text_turn("end")];
    let w = world(Router::new(script), vec![], text_result(&format!("mail has {SECRET}"), false), None, None).await;
    let turn_id = turn(&w).await;
    assert_eq!(parent_saw(&w, 1, "c1").0, format!("mail has {SECRET}"), "the value comes back untouched");
    assert_eq!(w.rules.scan_counts(), (0, 0, 0), "no scan ran");
    assert!(w.rules.rule_hits().is_empty());
    assert_eq!(finished(&w, &turn_id)[0].3, Filtered::None);
}
