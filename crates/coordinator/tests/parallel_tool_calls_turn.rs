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


use kubeclaw_coordinator::fake_sync::{Gate, Rendezvous};
use kubeclaw_coordinator::turn::{TOOL_CALL_BATCH_INTERRUPTED_MESSAGE, TOOL_CALL_FAILED_MESSAGE, TURN_ERROR_MESSAGE};

/// Fixes the order in which the calls of a batch FINISH: `a` answers after `b`, `b` after `c` (the reverse of call order).
fn finish_in_reverse(cap: FakeCapability) -> FakeCapability {
    let (gb, gc) = (Arc::new(Gate::new()), Arc::new(Gate::new()));
    cap.with_wait_for("a", gb.clone()).with_opens("b", gb).with_wait_for("b", gc.clone()).with_opens("c", gc)
}

/// A rendezvous that MUST be reached: the generous timeout is only a backstop, so a loaded machine never fails a correct run.
fn rv(target: usize) -> Arc<Rendezvous> {
    Arc::new(Rendezvous::new(target, Duration::from_secs(20)))
}

/// An in-flight counter that never waits (target 1 is reached by the first entry): read `peak()` / `entry_levels()` after the run.
fn tracker() -> Arc<Rendezvous> {
    rv(1)
}

/// A call's wall time inside the fake, so calls that WRONGLY overlap do so inside the tracker's window. A mutant that ignores the
/// schedule is thereby caught; a correct run never depends on it (it only widens a window that must stay empty).
const SPREAD: Duration = Duration::from_millis(250);

/// Makes the real result of `tool_use_id` unpersistable: a trigger refuses the one `tool` row that names it. The injected persist fault.
async fn inject_persist_fault(pool: &PgPool, tool_use_id: &str) {
    assert!(tool_use_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'), "{tool_use_id}");
    sqlx::query(&format!(
        "CREATE FUNCTION refuse_{tool_use_id}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected persist fault'; END $$"
    ))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(&format!(
        "CREATE TRIGGER refuse_{tool_use_id} BEFORE INSERT ON message FOR EACH ROW \
         WHEN (NEW.role = 'tool' AND NEW.content::text LIKE '%\"{tool_use_id}\"%' AND NEW.content::text NOT LIKE '%{TOOL_CALL_FAILED_MESSAGE}%') \
         EXECUTE FUNCTION refuse_{tool_use_id}()"
    ))
    .execute(pool)
    .await
    .unwrap();
}

/// Review Focus 1 (call-order persistence) and the overlap itself: three opted-in capability calls are in flight together, they FINISH in
/// the reverse of call order, and the `tool` rows are still `c1, c2, c3` with their own results.
/// Mutation that must make this fail: replace the `FuturesOrdered` by `FuturesUnordered` in `drive_parallel_segment` (rows follow
/// completion order); make `partition_segments` return one serial segment per call (peak is 1 and the rendezvous times out).
#[tokio::test]
async fn opted_in_calls_overlap_finish_in_any_order_and_persist_in_call_order() {
    let rv = rv(3);
    let cap = finish_in_reverse(echo_cap(&["a", "b", "c"]).with_rendezvous("a", rv.clone()).with_rendezvous("b", rv.clone()).with_rendezvous("c", rv.clone()));
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({})), call("c3", "echo__c", json!({}))]), done()];
    let w = world(script, cap, jobs_ok(&[])).await;
    run(&w).await.unwrap();
    assert_eq!(rv.peak(), 3, "all three calls were in flight at the same time");
    let rows = tool_rows(&w).await;
    assert_eq!(
        rows,
        vec![
            ("c1".to_string(), "a-out".to_string(), false),
            ("c2".to_string(), "b-out".to_string(), false),
            ("c3".to_string(), "c-out".to_string(), false),
        ],
        "call order, each row its own result, although they finished c, b, a"
    );
    assert_eq!(w.sink.last_end().error, None);
}

/// `KUBECLAW_TURN_TOOL_CONCURRENCY=1` is today's behaviour: the same opted-in calls run one after another.
/// Mutation that must make this fail: ignore `tool_concurrency()` in Step 9 (peak becomes 2).
#[tokio::test]
async fn concurrency_one_runs_opted_in_calls_one_after_another() {
    let tr = tracker();
    let cap = echo_cap(&["a", "b"]).with_delay(ECHO, SPREAD).with_rendezvous("a", tr.clone()).with_rendezvous("b", tr.clone());
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({}))]), done()];
    let w = world_with(script, cap, jobs_ok(&[]), |d, _| {
        d.turn_control = Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default().with_tool_concurrency(1));
    })
    .await;
    run(&w).await.unwrap();
    assert_eq!(tr.entry_levels(), vec![1, 1], "both calls ran, never two in flight");
    assert_eq!(tr.peak(), 1, "never two in flight");
    assert_eq!(ids(&tool_rows(&w).await), vec!["c1", "c2"]);
}

/// A call that is not opted in is a barrier: calls before it finish and are persisted first, calls after it start later, and it never
/// overlaps either side. `serial` is listed by the capability but is not in its `parallel_tools`.
/// Mutation that must make this fail: treat every capability call as eligible (the barrier call overlaps its neighbours).
#[tokio::test]
async fn a_call_that_is_not_opted_in_is_a_barrier_between_two_parallel_segments() {
    let (all, pair) = (tracker(), rv(2));
    let cap = echo_cap(&["a", "b", "c", "serial"])
        .with_delay(ECHO, SPREAD)
        .with_rendezvous("a", all.clone())
        .with_rendezvous("serial", all.clone())
        .with_rendezvous("b", all.clone())
        .with_rendezvous("c", all.clone())
        .with_rendezvous("b", pair.clone())
        .with_rendezvous("c", pair.clone());
    let script = vec![
        batch(vec![
            call("c1", "echo__a", json!({})),
            call("c2", "echo__serial", json!({})),
            call("c3", "echo__b", json!({})),
            call("c4", "echo__c", json!({})),
        ]),
        done(),
    ];
    let w = world(script, cap, jobs_ok(&[])).await;
    run(&w).await.unwrap();
    // segments: [a] (a run of one), [serial], [b, c]. Entry levels: a alone, serial alone, b alone, c together with b.
    assert_eq!(pair.peak(), 2, "positive control: b and c really overlapped");
    assert_eq!(all.entry_levels(), vec![1, 1, 1, 2], "only b and c overlapped");
    assert_eq!(all.peak(), 2);
    assert_eq!(ids(&tool_rows(&w).await), vec!["c1", "c2", "c3", "c4"]);
    let order: Vec<String> = w.cap.calls().into_iter().map(|c| c.2).filter(|t| !t.is_empty()).collect();
    assert_eq!(order[..3], ["a", "serial", "b"], "a barrier call starts only after everything before it was persisted: {order:?}");
}

/// The registry arm: two `parallel_safe` tools overlap, a plain tool after them does not.
/// Mutation that must make this fail: drop `manifest.parallel_safe` from `parallel_eligible`.
#[tokio::test]
async fn parallel_safe_registry_tools_overlap_and_a_plain_one_is_a_barrier() {
    let (all, pair) = (tracker(), rv(2));
    let jobs = jobs_ok(&["r1", "r2", "plain"])
        .with_rendezvous("r1", all.clone())
        .with_rendezvous("r2", all.clone())
        .with_rendezvous("plain", all.clone())
        .with_rendezvous("r1", pair.clone())
        .with_rendezvous("r2", pair.clone());
    let jobs = ["r1", "r2", "plain"].iter().fold(jobs, |j, t| j.with_hold(t, SPREAD));
    let script = vec![batch(vec![call("c1", "r1", json!({})), call("c2", "r2", json!({})), call("c3", "plain", json!({}))]), done()];
    let w = world(script, echo_cap(&[]), jobs).await;
    run(&w).await.unwrap();
    assert_eq!(pair.peak(), 2, "positive control: r1 and r2 really overlapped");
    assert_eq!(all.entry_levels(), vec![1, 2, 1], "r1 and r2 overlapped; plain ran alone afterwards");
    assert_eq!(tool_rows(&w).await.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["r1-out", "r2-out", "plain-out"]);
}

/// Review Focus 2 (failure texts). The real result of `c2` cannot be persisted (a trigger refuses the one row that carries it): `c1`
/// keeps its real result, `c2` (the failing call) gets the "failed" text, and `c3`, genuinely IN FLIGHT (held on a gate that never
/// opens), gets the "interrupted" text and is dropped (its future is cancelled). The notice of `c1` (before the failing index) and the
/// `on_turn_post` notice survive the failure's `drop_after`.
/// Mutation that must make this fail: pass an empty `interrupted` set in `end_batch_on_failure` (c3 reads "failed").
#[tokio::test]
async fn a_persist_failure_marks_the_failing_call_failed_and_an_in_flight_sibling_interrupted() {
    const RES: &str = "kubeclaw.on_tool_result";
    let rv = rv(3);
    let never = Arc::new(Gate::new());
    let cap = post_answer(
        echo_cap(&["a", "b", "c"])
            .with_rendezvous("a", rv.clone())
            .with_rendezvous("b", rv.clone())
            .with_rendezvous("c", rv.clone())
            .with_wait_for("c", never.clone()),
    )
    .with_endpoint_answer("http://gm.test/mcp", POST, text_result(""), Some(json!({"kubeclaw/notice": "post-note"})))
    .with_endpoint_answer("http://nf.test/mcp", RES, text_result(""), None)
    .with_notice_per_tool_use("http://nf.test/mcp", RES, "seen-");
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({})), call("c3", "echo__c", json!({}))]), done()];
    let w = world(script, cap, jobs_ok(&[])).await;
    seed_guard(&w, "nf", RES).await;
    seed_post_reporter(&w).await;
    inject_persist_fault(&w.pool, "c2").await;
    let started = std::time::Instant::now();
    let _ = run(&w).await;
    assert!(started.elapsed() < Duration::from_secs(15), "the held sibling did not stall the failing turn");
    assert_eq!(rv.peak(), 3, "positive control: c3 really was in flight");
    assert_eq!((rv.cancelled(), rv.in_flight()), (1, 0), "c3 was dropped (cancelled), c1 and c2 finished");
    assert!(!never.is_open());
    assert_eq!(
        tool_rows(&w).await,
        vec![
            ("c1".to_string(), "a-out".to_string(), false),
            ("c2".to_string(), TOOL_CALL_FAILED_MESSAGE.to_string(), true),
            ("c3".to_string(), TOOL_CALL_BATCH_INTERRUPTED_MESSAGE.to_string(), true),
        ]
    );
    assert_eq!(w.sink.last_end().error.as_deref(), Some(TURN_ERROR_MESSAGE));
    let queued: Vec<(String, String)> =
        sqlx::query_as("SELECT capability, text FROM hook_notice ORDER BY capability").fetch_all(&w.pool).await.unwrap();
    assert_eq!(
        queued,
        vec![("gm".to_string(), "post-note".to_string()), ("nf".to_string(), "seen-c1".to_string())],
        "the notice of the call before the failing index and the on_turn_post notice survive the failure"
    );
}

/// A policy engine that fails (an infrastructure `Err`, not a deny) on every check of one resource. The listing never authorizes a
/// capability tool by its own resource (it reads the grants), so only the admission of that call errors.
struct ErrOnRecheck {
    inner: kubeclaw_policy::SqlPolicyEngine,
    resource: &'static str,
    seen: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl kubeclaw_policy::PolicyEngine for ErrOnRecheck {
    async fn authorize(&self, req: &kubeclaw_policy::AuthzRequest) -> anyhow::Result<kubeclaw_policy::Decision> {
        if req.resource.0 == self.resource {
            self.seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            anyhow::bail!("policy store down");
        }
        self.inner.authorize(req).await
    }
    async fn effective_grants(&self, p: PrincipalId) -> anyhow::Result<kubeclaw_policy::PermissionSet> {
        self.inner.effective_grants(p).await
    }
}

/// Admission short-circuit (spec 8.1): the admission of `c2` returns `Err`; `c1`, already dispatched, is persisted with its real result,
/// and `c3` is never admitted: its tool is never entered (the rendezvous on `c` saw nothing in flight and nothing cancelled). Both `c2` and
/// `c3` read "failed". (A sibling cannot be in flight BEHIND a failing admission: admission is serial, so `c3` is exactly the call that
/// the short-circuit keeps from starting; the in-flight sibling case is the persist-failure test above.)
/// Mutation that must make this fail: drop the `failed` check at the top of `admit_call` (the capability receives a call of `c`).
#[tokio::test]
async fn an_admission_error_stops_later_admissions_and_never_starts_them() {
    let never_entered = tracker();
    let cap = post_answer(echo_cap(&["a", "b", "c"])).with_rendezvous("c", never_entered.clone());
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({})), call("c3", "echo__c", json!({}))]), done()];
    let w = world_with(script, cap, jobs_ok(&[]), |d, pool| {
        d.policy = Arc::new(ErrOnRecheck {
            inner: kubeclaw_policy::SqlPolicyEngine::new(pool.clone()),
            resource: "capability:echo/b",
            seen: Default::default(),
        });
    })
    .await;
    seed_post_reporter(&w).await;
    let _ = run(&w).await;
    assert_eq!(
        tool_rows(&w).await,
        vec![
            ("c1".to_string(), "a-out".to_string(), false),
            ("c2".to_string(), TOOL_CALL_FAILED_MESSAGE.to_string(), true),
            ("c3".to_string(), TOOL_CALL_FAILED_MESSAGE.to_string(), true),
        ]
    );
    // I3: the failing call has exactly one `error` tool metric with its name, source and a duration; the finished call keeps its normal
    // label; the never-admitted call records nothing. Read through the opted-in `on_turn_post` report, which a failed turn still sends.
    let tools = post_tools(&w);
    let seen: Vec<(&str, &str, &str)> =
        tools.iter().map(|t| (t["name"].as_str().unwrap(), t["source"].as_str().unwrap(), t["outcome"].as_str().unwrap())).collect();
    assert_eq!(seen, vec![("echo__a", "capability", "ok"), ("echo__b", "capability", "error")]);
    assert!(tools[1]["duration_ms"].is_u64(), "{tools:?}");
    assert_eq!((never_entered.peak(), never_entered.cancelled()), (0, 0), "the never-admitted call was not dispatched");
    let called: Vec<String> = w.cap.calls().into_iter().map(|c| c.2).filter(|t| !t.is_empty()).collect();
    assert!(!called.iter().any(|t| t == "c"), "the never-admitted call was not dispatched: {called:?}");
    assert!(!called.iter().any(|t| t == "b"), "the call whose admission failed was not dispatched: {called:?}");
}

/// A policy engine that is slow to authorize one resource, so two concurrent consultations of the same guard are both inside the
/// authorization window at once unless the memo makes the second wait. The delay only widens a window that the memo keeps empty.
struct SlowAuthz {
    inner: kubeclaw_policy::SqlPolicyEngine,
    resource: &'static str,
    delay: Duration,
}

#[async_trait::async_trait]
impl kubeclaw_policy::PolicyEngine for SlowAuthz {
    async fn authorize(&self, req: &kubeclaw_policy::AuthzRequest) -> anyhow::Result<kubeclaw_policy::Decision> {
        if req.resource.0 == self.resource {
            tokio::time::sleep(self.delay).await;
        }
        self.inner.authorize(req).await
    }
    async fn effective_grants(&self, p: PrincipalId) -> anyhow::Result<kubeclaw_policy::PermissionSet> {
        self.inner.effective_grants(p).await
    }
}

/// Review Focus 4 (the guard-authorization memo): three concurrent calls consult one `on_tool_result` guard, and the guard is authorized
/// (so audited in `authz_audit`) once for the turn: the listing's row plus ONE memoised decision. The guard's authorization is slow, so
/// a non-atomic check-then-set has every consultation inside it at once.
/// Mutation that must make this fail: revert `GuardAuthz::decide` to a `get` then `set` around the `.await` (the count becomes 4).
#[tokio::test]
async fn concurrent_calls_authorize_a_result_guard_exactly_once() {
    const RES: &str = "kubeclaw.on_tool_result";
    let rv = rv(3);
    let cap = echo_cap(&["a", "b", "c"])
        .with_rendezvous("a", rv.clone())
        .with_rendezvous("b", rv.clone())
        .with_rendezvous("c", rv.clone())
        .with_endpoint_answer("http://ga.test/mcp", RES, text_result(""), None);
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({})), call("c3", "echo__c", json!({}))]), done()];
    let w = world_with(script, cap, jobs_ok(&[]), |d, pool| {
        d.policy = Arc::new(SlowAuthz {
            inner: kubeclaw_policy::SqlPolicyEngine::new(pool.clone()),
            resource: "capability:ga",
            delay: Duration::from_millis(300),
        });
    })
    .await;
    seed_guard(&w, "ga", RES).await;
    run(&w).await.unwrap();
    assert_eq!(rv.peak(), 3);
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'capability:ga' AND verb = 'invoke'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let rows: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT verdict, reason, turn_id FROM authz_audit WHERE resource = 'capability:ga' ORDER BY id").fetch_all(&w.pool).await.unwrap();
    // two rows: the tool listing at the start of the turn, and the ONE memoised decision of the turn's three concurrent guard consultations
    assert_eq!(audited, 2, "listing + exactly one memoised decision, not one per call: {rows:?}");
    let consulted = w.cap.calls().into_iter().filter(|c| c.2 == RES).count();
    assert_eq!(consulted, 3, "positive control: the guard really ran for every call");
}

/// Review Focus 3 (notices follow position, not completion order): each call's `on_tool_result` guard answers a DIFFERENT notice; the calls
/// finish `c3, c2, c1`; the one queued notice is the one of the lowest position, `c1`'s.
/// Mutation that must make this fail: make `NoticeBuffer::add_at` keep the first added instead of the lowest position (it keeps `c3`'s).
#[tokio::test]
async fn the_queued_notice_is_the_lowest_position_whatever_the_completion_order() {
    const RES: &str = "kubeclaw.on_tool_result";
    let rv = rv(3);
    let cap = finish_in_reverse(
        echo_cap(&["a", "b", "c"]).with_rendezvous("a", rv.clone()).with_rendezvous("b", rv.clone()).with_rendezvous("c", rv.clone()),
    )
    .with_endpoint_answer("http://nf.test/mcp", RES, text_result(""), None)
    .with_notice_per_tool_use("http://nf.test/mcp", RES, "seen-");
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({})), call("c3", "echo__c", json!({}))]), done()];
    let w = world(script, cap, jobs_ok(&[])).await;
    seed_guard(&w, "nf", RES).await;
    run(&w).await.unwrap();
    assert_eq!(rv.peak(), 3);
    let queued: Vec<(String, String)> = sqlx::query_as("SELECT capability, text FROM hook_notice ORDER BY capability").fetch_all(&w.pool).await.unwrap();
    assert_eq!(queued, vec![("nf".to_string(), "seen-c1".to_string())], "one notice per (hook, capability): the lowest position's");
}
