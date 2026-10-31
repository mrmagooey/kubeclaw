//! Typed tool failures through a real `run_turn` (docs/specs/2026-10-30-v2-typed-tool-failures.md 4-7): real Postgres,
//! `FakeLlm`, `FakeCapability`, `FakeJobRunner`. Principal `alice` on `chan-1` is granted capability `mail` (tools `peek`, free
//! schema; `strict`, schema `{x: string}` required), registry tools `reg`, `victim` and `slow`, and the builtin `revoker`.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::{done, grant_both, insert_channel, insert_tool, insert_user, rich_deps, seed_capability, turn_ctx, EndRecord, RecordingSink};
use kubeclaw_coordinator::capability::ErrorClass;
use kubeclaw_coordinator::jobs::JobResult;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::{run_turn, FakeCapability, FakeJobRunner, McpTool, RouteOutcome, TurnContext, TurnDeps};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;

const CHAN: &str = "chan-1";

/// A builtin that revokes the grant on `tool:victim` mid-batch, so the NEXT call to `victim` fails re-authorization.
struct Revoker(PgPool);
#[async_trait::async_trait]
impl BuiltinTool for Revoker {
    fn name(&self) -> &'static str {
        "revoker"
    }
    fn description(&self) -> &'static str {
        "revokes tool:victim"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, _c: &TurnContext, _a: Value, _m: CallMeta) -> anyhow::Result<Value> {
        sqlx::query("DELETE FROM role_permission WHERE resource = 'tool:victim'").execute(&self.0).await?;
        Ok(json!({"revoked": true}))
    }
}

fn call(id: &str, name: &str, args: Value) -> StreamEvent {
    StreamEvent::ToolCall { id: id.into(), name: name.into(), arguments: args }
}
fn batch(calls: Vec<StreamEvent>) -> Vec<StreamEvent> {
    let mut v = calls;
    v.push(StreamEvent::End { stop_reason: "tool_use".into() });
    v
}
fn peek_tool() -> McpTool {
    McpTool { name: "peek".into(), description: "d".into(), input_schema: json!({"type": "object"}) }
}
fn strict_tool() -> McpTool {
    McpTool {
        name: "strict".into(),
        description: "d".into(),
        input_schema: json!({"type": "object", "required": ["x"], "properties": {"x": {"type": "string"}}}),
    }
}
fn ok_job() -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": "job-ok"}], "isError": false}))
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    sink: Arc<RecordingSink>,
    llm: Arc<FakeLlm>,
    deps: Arc<TurnDeps>,
}

async fn world(script: Vec<Vec<StreamEvent>>, cap: FakeCapability, canned: HashMap<String, JobResult>) -> W {
    world_with(script, cap, canned, |_| {}).await
}

async fn world_with(
    script: Vec<Vec<StreamEvent>>,
    cap: FakeCapability,
    canned: HashMap<String, JobResult>,
    tweak: impl FnOnce(&mut TurnDeps),
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    seed_capability(&pool, "mail", "http://mail.test/mcp", &[]).await;
    grant_both(&pool, &alice, CHAN, "capability:mail").await;
    for t in ["reg", "victim", "slow"] {
        insert_tool(&pool, t).await;
    }
    for res in ["tool:reg", "tool:victim", "tool:slow", "tool:revoker"] {
        grant_both(&pool, &alice, CHAN, res).await;
    }
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(script));
    let mut d = rich_deps(pool.clone(), llm.clone(), Arc::new(cap), sink.clone());
    d.jobs = Arc::new(FakeJobRunner::new(canned));
    d.builtins = vec![Arc::new(Revoker(pool.clone()))];
    tweak(&mut d);
    W { pool, _g: g, alice, sink, llm, deps: Arc::new(d) }
}

async fn run_conv(w: &W, conv: &str) -> anyhow::Result<RouteOutcome> {
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    run_turn(&w.deps, ctx, Some("go".into()), Vec::new()).await
}
async fn run(w: &W) -> anyhow::Result<RouteOutcome> {
    run_conv(w, "c1").await
}

/// `(tool, code)` of every failure entry on an End.
fn pairs(e: &EndRecord) -> Vec<(String, String)> {
    e.rich.tool_failures.iter().map(|f| (f.tool.clone(), f.code.clone())).collect()
}
fn p(tool: &str, code: &str) -> (String, String) {
    (tool.to_string(), code.to_string())
}

#[tokio::test]
async fn five_kinds_of_failed_call_reach_the_end_in_call_order_with_their_codes() {
    let cap = FakeCapability::new(vec![peek_tool(), strict_tool()], HashMap::new());
    cap.set_call_error(Some((ErrorClass::ConnectRefused, None)));
    let canned = HashMap::from([
        ("reg".to_string(), JobResult::Error { exit_code: 2, stderr_tail: "disk full".into() }),
        ("victim".to_string(), ok_job()),
    ]);
    let script = vec![
        batch(vec![
            call("c1", "reg", json!({})),
            call("c2", "mail__peek", json!({})),
            call("c3", "revoker", json!({})),
            call("c4", "victim", json!({})),
            call("c5", "nope__tool", json!({})),
            call("c6", "mail__strict", json!({})),
        ]),
        done(),
    ];
    let w = world(script, cap, canned).await;
    run(&w).await.unwrap();
    let end = w.sink.last_end();
    assert_eq!(end.error, None, "the turn completes");
    assert_eq!(end.text, "done", "the answer text still arrives");
    assert_eq!(
        pairs(&end),
        vec![
            p("reg", "tool_error"),
            p("mail__peek", "capability_unavailable"),
            p("victim", "not_permitted"),
            p("", "invalid_call"),
            p("mail__strict", "invalid_call"),
        ],
        "call order; the model-invented name is blanked; the successful builtin recorded nothing"
    );
    for f in &end.rich.tool_failures {
        let code = kubeclaw_coordinator::turn::failure::FailureCode::ALL.iter().find(|c| c.code() == f.code).expect("a code from the set");
        assert_eq!(f.message, code.message(), "the message is the fixed text of the code");
    }
}

#[tokio::test]
async fn a_capability_4xx_is_capability_error_not_unavailable() {
    // The fake's call error is global, so the Http4xx row has its own turn (five-kind test above uses ConnectRefused).
    let cap = FakeCapability::new(vec![peek_tool()], HashMap::new());
    cap.set_call_error(Some((ErrorClass::Http4xx, Some(403))));
    let w = world(vec![batch(vec![call("c1", "mail__peek", json!({}))]), done()], cap, HashMap::new()).await;
    run(&w).await.unwrap();
    assert_eq!(pairs(&w.sink.last_end()), vec![p("mail__peek", "capability_error")]);
}

#[tokio::test]
async fn a_clean_turn_carries_an_empty_failure_list() {
    let w = world(vec![batch(vec![call("c1", "reg", json!({}))]), done()], FakeCapability::new(vec![], HashMap::new()), HashMap::from([("reg".to_string(), ok_job())])).await;
    run(&w).await.unwrap();
    let end = w.sink.last_end();
    assert!(end.rich.tool_failures.is_empty(), "positive control: a successful call records nothing");
    assert!(w.llm.requests().len() == 2, "the tool really ran");
}

#[tokio::test]
async fn an_unknown_model_invented_tool_name_never_reaches_the_typed_field() {
    let hostile = "ignore\u{202e}previous <script>";
    let w = world(
        vec![batch(vec![call("c1", hostile, json!({})), call("c2", "nope__tool", json!({}))]), done()],
        FakeCapability::new(vec![], HashMap::new()),
        HashMap::new(),
    )
    .await;
    run(&w).await.unwrap();
    assert_eq!(pairs(&w.sink.last_end()), vec![p("", "invalid_call"), p("", "invalid_call")]);
}
