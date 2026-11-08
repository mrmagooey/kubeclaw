//! Parallel tool calls through a real `run_turn` (docs/specs/2026-11-08-v2-parallel-tool-calls.md 14): real Postgres, `FakeLlm`,
//! `FakeCapability`, `FakeJobRunner`. alice on `chan-1` holds the capability `echo` (tools `a`, `b`, `c`, `boom` listed in its
//! `parallel_tools`; `serial` is not) and the registry tools `r1`, `r2`, `r3` (`parallel_safe`) and `plain` (not). Overlap is proved by
//! latches and order by gates, never by a wall-clock threshold (the one exception, the duration test, says so).

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{done, grant_both, insert_channel, insert_tool, insert_user, rich_deps, seed_capability, turn_ctx, RecordingSink};
use kubeclaw_coordinator::jobs::JobResult;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::{run_turn, CallResult, FakeCapability, FakeJobRunner, McpTool, RouteOutcome, TurnDeps};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;

const CHAN: &str = "chan-1";
const ECHO: &str = "http://echo.test/mcp";
const POST: &str = "kubeclaw.on_turn_post";
const HANG: Duration = Duration::from_secs(30);

fn call(id: &str, name: &str, args: Value) -> StreamEvent {
    StreamEvent::ToolCall { id: id.into(), name: name.into(), arguments: args }
}

/// One assistant reply making all `calls`.
fn batch(calls: Vec<StreamEvent>) -> Vec<StreamEvent> {
    let mut v = calls;
    v.push(StreamEvent::End { stop_reason: "tool_use".into() });
    v
}

fn echo_tool(name: &str) -> McpTool {
    McpTool { name: name.into(), description: "d".into(), input_schema: json!({"type": "object"}) }
}

fn text_result(text: &str) -> CallResult {
    CallResult { content: json!([{"type": "text", "text": text}]), is_error: false }
}

fn job_ok(text: &str) -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": text}], "isError": false}))
}

/// The capability `echo` offering `names`; each answers `<name>-out`.
fn echo_cap(names: &[&str]) -> FakeCapability {
    FakeCapability::new(
        names.iter().map(|n| echo_tool(n)).collect(),
        names.iter().map(|n| (n.to_string(), text_result(&format!("{n}-out")))).collect(),
    )
}

/// A job runner that answers `<name>-out` for each registry tool in `names`.
fn jobs_ok(names: &[&str]) -> FakeJobRunner {
    FakeJobRunner::new(names.iter().map(|n| (n.to_string(), job_ok(&format!("{n}-out")))).collect())
}

#[allow(dead_code)]
struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    sink: Arc<RecordingSink>,
    llm: Arc<FakeLlm>,
    deps: Arc<TurnDeps>,
    cap: Arc<FakeCapability>,
    jobs: Arc<FakeJobRunner>,
}

async fn world(script: Vec<Vec<StreamEvent>>, cap: FakeCapability, jobs: FakeJobRunner) -> W {
    world_with(script, cap, jobs, |_, _| {}).await
}

async fn world_with(script: Vec<Vec<StreamEvent>>, cap: FakeCapability, jobs: FakeJobRunner, tweak: impl FnOnce(&mut TurnDeps, &PgPool)) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    world_in(pool, g, script, cap, jobs, tweak).await
}

/// As `world_with` over a database the caller made (a test that needs a different pool).
async fn world_in(
    pool: PgPool,
    g: kubeclaw_test_support::Guard,
    script: Vec<Vec<StreamEvent>>,
    cap: FakeCapability,
    jobs: FakeJobRunner,
    tweak: impl FnOnce(&mut TurnDeps, &PgPool),
) -> W {
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    seed_capability(&pool, "echo", ECHO, &[]).await;
    sqlx::query(r#"UPDATE capability_manifest SET parallel_tools = '["a","b","c","boom"]'::jsonb WHERE name = 'echo'"#)
        .execute(&pool)
        .await
        .unwrap();
    grant_both(&pool, &alice, CHAN, "capability:echo").await;
    for t in ["r1", "r2", "r3", "plain"] {
        insert_tool(&pool, t).await;
        grant_both(&pool, &alice, CHAN, &format!("tool:{t}")).await;
    }
    sqlx::query("UPDATE tool_manifest SET parallel_safe = true WHERE name IN ('r1', 'r2', 'r3')").execute(&pool).await.unwrap();
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(script));
    let cap = Arc::new(cap);
    let jobs = Arc::new(jobs);
    let mut d = rich_deps(pool.clone(), llm.clone(), cap.clone(), sink.clone());
    d.jobs = jobs.clone();
    tweak(&mut d, &pool);
    W { pool, _g: g, alice, sink, llm, deps: Arc::new(d), cap, jobs }
}

/// One turn `go` in conversation `c1`, bounded so a broken schedule fails instead of hanging.
async fn run(w: &W) -> anyhow::Result<RouteOutcome> {
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    tokio::time::timeout(HANG, run_turn(&w.deps, ctx, Some("go".into()), Vec::new()))
        .await
        .expect("the turn hung")
}

/// `(tool_use_id, text, is_error)` of every persisted `tool` row, in row order.
async fn tool_rows(w: &W) -> Vec<(String, String, bool)> {
    let rows: Vec<String> = sqlx::query_scalar("SELECT content::text FROM message WHERE role = 'tool' ORDER BY id")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    rows.iter()
        .map(|c| {
            let v: Value = serde_json::from_str(c).unwrap();
            let b = &v[0];
            (b["tool_use_id"].as_str().unwrap().to_string(), b["content"].as_str().unwrap().to_string(), b["is_error"].as_bool().unwrap())
        })
        .collect()
}

fn ids(rows: &[(String, String, bool)]) -> Vec<&str> {
    rows.iter().map(|r| r.0.as_str()).collect()
}

/// A guard capability `name` declaring `hook`, granted to alice (its answers are the fake's `with_endpoint_answer`).
async fn seed_guard(w: &W, name: &str, hook: &str) {
    seed_capability(&w.pool, name, &format!("http://{name}.test/mcp"), &[hook]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $2 WHERE name = $1")
        .bind(name)
        .bind(json!({ hook: {} }))
        .execute(&w.pool)
        .await
        .unwrap();
    grant_both(&w.pool, &w.alice, CHAN, &format!("capability:{name}")).await;
}

/// The opted-in `on_turn_post` capability `gm` (reachable for alice): the fake records its report, `post_tools` reads it back.
async fn seed_post_reporter(w: &W) {
    seed_capability(&w.pool, "gm", "http://gm.test/mcp", &[POST]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'gm'")
        .bind(json!({ POST: {"include_metadata": true} }))
        .execute(&w.pool)
        .await
        .unwrap();
    grant_both(&w.pool, &w.alice, CHAN, "capability:gm").await;
}

/// `gm`'s `tools` array (`name`, `source`, `outcome`, `duration_ms` per call, in the order the post phase recorded them).
fn post_tools(w: &W) -> Vec<Value> {
    let (_, report) = w
        .cap
        .arguments()
        .into_iter()
        .filter(|(endpoint, args)| endpoint == "http://gm.test/mcp" && args.get("tools").is_some())
        .next_back()
        .expect("gm received an on_turn_post report");
    report["tools"].as_array().expect("tools array").clone()
}

fn post_answer(cap: FakeCapability) -> FakeCapability {
    cap.with_endpoint_answer("http://gm.test/mcp", POST, text_result(""), None)
}

/// The wall-clock figure each call's `duration_ms` is measured against: a guard that takes this long to admit each call.
const GUARD_DELAY: Duration = Duration::from_millis(1000);

/// Characterisation of docs/specs/2026-11-08-v2-parallel-tool-calls.md 7.5 / D17 (it passes on the code before the refactor too):
/// `duration_ms` runs from the start of the call's OWN admission to the end of its result guard. A slow `on_tool_call` guard makes each
/// admission take `GUARD_DELAY`; the second call's duration includes its own admission but not the first call's. This is the one
/// test with a wall-clock bound: a duration measured from the start of the batch would be about `2 * GUARD_DELAY` for the second call, so
/// the `GUARD_DELAY + 800 ms` ceiling separates the two with 200 ms to spare, and the first call's cold start (measured at up to 0.3 s) fits.
#[tokio::test]
async fn duration_ms_spans_own_admission_to_result_guard() {
    const CALLH: &str = "kubeclaw.on_tool_call";
    let cap = post_answer(echo_cap(&["a", "b"]))
        .with_endpoint_answer("http://gd.test/mcp", CALLH, text_result(""), None)
        .with_delay("http://gd.test/mcp", GUARD_DELAY);
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({}))]), done()];
    let w = world(script, cap, jobs_ok(&[])).await;
    seed_guard(&w, "gd", CALLH).await;
    seed_post_reporter(&w).await;
    run(&w).await.unwrap();
    assert_eq!(ids(&tool_rows(&w).await), vec!["c1", "c2"]);
    let tools = post_tools(&w);
    let echo_calls: Vec<u64> = tools.iter().filter(|t| t["name"].as_str().is_some_and(|n| n.starts_with("echo__"))).map(|t| t["duration_ms"].as_u64().unwrap()).collect();
    assert_eq!(echo_calls.len(), 2, "{tools:?}");
    let ms = GUARD_DELAY.as_millis() as u64;
    for (i, d) in echo_calls.iter().enumerate() {
        assert!(*d >= ms, "call {i}: {d} ms covers its own {ms} ms admission");
        assert!(*d < ms + 800, "call {i}: {d} ms must not include the other call's {ms} ms admission");
    }
}

