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
    McpTool { name: name.into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }
}

fn text_result(text: &str) -> CallResult {
    CallResult { content: json!([{"type": "text", "text": text}]), is_error: false, structured_content: None }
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
    // a barrier call starts only after everything before it was persisted, and the next segment only after the barrier; b and c are
    // admitted in call order but may be dispatched in either order, so only the segment boundaries are asserted
    assert_eq!(order[..2], ["a", "serial"], "{order:?}");
    let mut tail = order[2..].to_vec();
    tail.sort();
    assert_eq!(tail, ["b", "c"], "{order:?}");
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

// ---------------------------------------------------------------------------------------------------------------------------------
// Task 8b: barriers, approval, quota, refusals, cancel, deadline, pool pressure, tasks
// ---------------------------------------------------------------------------------------------------------------------------------

use kubeclaw_coordinator::turn::approval::Decision;
use kubeclaw_coordinator::turn::control::{Admission, Canceller, Entered, Owner, SlotKey, TurnControl};
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::turn::{OutboundRich, TOOL_CALL_INTERRUPTED_MESSAGE};
use kubeclaw_coordinator::{OutboundSink, TurnContext};

const NATIVE: &str = "alice-native";

/// `a` answers only after `b` did (the reverse of call order for the pair).
fn a_after_b(cap: FakeCapability) -> FakeCapability {
    let g = Arc::new(Gate::new());
    cap.with_wait_for("a", g.clone()).with_opens("b", g)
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

/// Records every ephemeral prompt (the approval prompt arrives through `send_ephemeral_reply`) and every terminal End.
#[derive(Default)]
struct PromptSink {
    prompts: std::sync::Mutex<Vec<String>>,
    ends: std::sync::Mutex<Vec<(String, Option<String>)>>,
}

#[async_trait::async_trait]
impl OutboundSink for PromptSink {
    fn bind_turn(&self, _t: &str, _i: &str) {}
    async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(&self, t: &str, _text: &str, e: Option<String>, _r: OutboundRich) -> anyhow::Result<RouteOutcome> {
        self.ends.lock().unwrap().push((t.to_string(), e));
        Ok(RouteOutcome::Delivered)
    }
    async fn send_end_coded(&self, t: &str, code: &str, _m: &str) -> anyhow::Result<RouteOutcome> {
        self.ends.lock().unwrap().push((t.to_string(), Some(code.to_string())));
        Ok(RouteOutcome::Delivered)
    }
    async fn send_ephemeral_reply(&self, _running: &str, _fresh: &str, _conv: &str, text: &str) -> RouteOutcome {
        self.prompts.lock().unwrap().push(text.to_string());
        RouteOutcome::Delivered
    }
}

fn key() -> SlotKey {
    SlotKey::new(CHAN, "c1")
}

struct Running {
    handle: tokio::task::JoinHandle<anyhow::Result<RouteOutcome>>,
}

/// Admits and spawns one turn in `c1`; the slot is held for the turn's life (what the channel service does), so `cancel_for_owner` finds it.
async fn spawn_turn(w: &W) -> Running {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    ctx.native_identity = Some(NATIVE.to_string());
    let slot = match w.deps.turn_control.enter(
        key(),
        Admission { turn_id: ctx.turn_id.0.clone(), owner: Owner::new(w.alice, NATIVE), idempotency_key: None },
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

async fn finish(r: Running) {
    tokio::time::timeout(HANG, r.handle).await.expect("turn hung").unwrap().expect("run_turn");
}

/// Polls until `cond` holds, bounded.
async fn until(what: &str, cond: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// A built-in is never eligible: it splits the neighbouring eligible calls into two segments and runs through the plain serial path.
/// Mutation that must make this fail: let `parallel_eligible` return true for a `ToolSource::Builtin`.
#[tokio::test]
async fn a_builtin_is_a_barrier() {
    let tr = tracker();
    let cap = echo_cap(&["a", "b"]).with_delay(ECHO, SPREAD).with_rendezvous("a", tr.clone()).with_rendezvous("b", tr.clone());
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "ping", json!({})), call("c3", "echo__b", json!({}))]), done()];
    let w = world_with(script, cap, jobs_ok(&[]), |d, _| d.builtins = vec![Arc::new(Ping)]).await;
    grant_both(&w.pool, &w.alice, CHAN, "tool:ping").await;
    run(&w).await.unwrap();
    assert_eq!(tr.entry_levels(), vec![1, 1], "a and b never overlapped: the built-in sat between them");
    assert_eq!(tr.peak(), 1);
    let rows = tool_rows(&w).await;
    assert_eq!(ids(&rows), vec!["c1", "c2", "c3"]);
    assert!(rows[1].1.contains("pong"), "the built-in really ran: {:?}", rows[1]);
}

/// A tool that is BOTH opted in and approval-gated is a barrier: the calls around it never overlap, and it still prompts. The user
/// approves; the three rows are in call order.
/// Mutation that must make this fail: drop `!capability.approval_gated(..)` from `parallel_eligible` (the prompt would then be asked
/// inside a parallel segment and a and c would meet).
#[tokio::test]
async fn a_gated_call_never_overlaps_and_still_prompts() {
    let tr = tracker();
    let cap = echo_cap(&["a", "b", "c"]).with_delay(ECHO, SPREAD).with_rendezvous("a", tr.clone()).with_rendezvous("c", tr.clone());
    let sink = Arc::new(PromptSink::default());
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({})), call("c3", "echo__c", json!({}))]), done()];
    let sink2 = sink.clone();
    let w = world_with(script, cap, jobs_ok(&[]), move |d, _| d.outbound = sink2).await;
    sqlx::query(r#"UPDATE capability_manifest SET approval_tools = '["b"]'::jsonb, parallel_tools = '["a","b","c"]'::jsonb WHERE name = 'echo'"#)
        .execute(&w.pool)
        .await
        .unwrap();
    let r = spawn_turn(&w).await;
    until("the approval prompt", || !sink.prompts.lock().unwrap().is_empty()).await;
    let prompt = sink.prompts.lock().unwrap()[0].clone();
    let code = prompt.split("/approve ").nth(1).expect("an approve line")[..6].to_string();
    assert_eq!(tool_rows(&w).await.len(), 1, "only a's row exists while the prompt for b is pending: a was persisted first");
    w.deps.turn_control.approvals().decide(&key(), &Owner::new(w.alice, NATIVE), &code, Decision::Approve).expect("the owner approves");
    finish(r).await;
    assert_eq!(tr.entry_levels(), vec![1, 1], "a and c never met: the gated call between them is a barrier");
    assert_eq!(sink.prompts.lock().unwrap().len(), 1, "exactly one prompt");
    assert_eq!(tool_rows(&w).await.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["a-out", "b-out", "c-out"]);
}

/// A name the model invented is a barrier and gets today's "unknown tool" result; its neighbours still run.
#[tokio::test]
async fn an_unknown_tool_name_in_a_batch_is_a_barrier_with_the_unknown_tool_result() {
    let tr = tracker();
    let cap = echo_cap(&["a", "b"]).with_delay(ECHO, SPREAD).with_rendezvous("a", tr.clone()).with_rendezvous("b", tr.clone());
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__ghost", json!({})), call("c3", "echo__b", json!({}))]), done()];
    let w = world(script, cap, jobs_ok(&[])).await;
    run(&w).await.unwrap();
    assert_eq!(tr.entry_levels(), vec![1, 1]);
    let rows = tool_rows(&w).await;
    assert_eq!(rows[1], ("c2".to_string(), "unknown tool echo__ghost".to_string(), true));
    assert_eq!((rows[0].1.as_str(), rows[2].1.as_str()), ("a-out", "b-out"));
}

/// A background tool is never run inside the turn; even with `parallel_safe` set by hand it stays a barrier.
/// Mutation that must make this fail: drop `background_deadline_seconds.is_none()` from the registry arm of `parallel_eligible`.
#[tokio::test]
async fn a_background_tool_with_parallel_safe_set_by_hand_is_a_barrier() {
    let tr = tracker();
    let jobs = jobs_ok(&["r1", "r2", "bg"]);
    let jobs = ["r1", "r2", "bg"].iter().fold(jobs, |j, t| j.with_hold(t, SPREAD)).with_rendezvous("r1", tr.clone()).with_rendezvous("r2", tr.clone()).with_rendezvous("bg", tr.clone());
    let script = vec![batch(vec![call("c1", "r1", json!({})), call("c2", "bg", json!({})), call("c3", "r2", json!({}))]), done()];
    let w = world(script, echo_cap(&[]), jobs).await;
    common::insert_background_tool(&w.pool, "bg", 60, json!({})).await;
    grant_both(&w.pool, &w.alice, CHAN, "tool:bg").await;
    sqlx::query("UPDATE tool_manifest SET parallel_safe = true WHERE name = 'bg'").execute(&w.pool).await.unwrap();
    run(&w).await.unwrap();
    assert_eq!(tr.peak(), 1, "r1 and r2 never overlapped the background tool between them (the tracker also sees a run of bg)");
    assert_eq!(ids(&tool_rows(&w).await), vec!["c1", "c2", "c3"]);
}

/// Quota is consumed in admission, which is serial in call order: a bucket allowing two of three runs calls 1 and 2 and refuses call 3,
/// whatever the finish order.
/// Mutation that must make this fail: admit the calls of a segment in completion order.
#[tokio::test]
async fn quota_exhaustion_refuses_in_call_order() {
    let rv = rv(2);
    let cap = a_after_b(echo_cap(&["a", "b", "c"]).with_rendezvous("a", rv.clone()).with_rendezvous("b", rv.clone()));
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({})), call("c3", "echo__c", json!({}))]), done()];
    let w = world(script, cap, jobs_ok(&[])).await;
    sqlx::query(
        "INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'tool_invocation', 2, 2, 0)",
    )
    .bind(w.alice.0)
    .execute(&w.pool)
    .await
    .unwrap();
    // b finishes before a (reversed), and c3 is the call without a token
    run(&w).await.unwrap();
    assert_eq!(rv.peak(), 2, "positive control: a and b overlapped");
    let rows = tool_rows(&w).await;
    assert_eq!((rows[0].1.as_str(), rows[1].1.as_str()), ("a-out", "b-out"));
    assert!(rows[2].1.starts_with("quota exceeded for tool_invocation") && rows[2].2, "{:?}", rows[2]);
    assert!(!w.cap.calls().iter().any(|c| c.2 == "c"), "the refused call never reached the capability");
}

/// A refusal inside a parallel segment is that call's ready result; its siblings still run, overlapped, and the row order is call order.
#[tokio::test]
async fn an_admission_refusal_inside_a_segment_is_that_calls_ready_result_and_siblings_run() {
    let rv = rv(2);
    let cap = echo_cap(&["a", "b"]).with_rendezvous("a", rv.clone()).with_rendezvous("b", rv.clone());
    // c2 is `a` called with a string where the schema wants an object: refused at admission, in the middle of the segment
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__a", json!("not an object")), call("c3", "echo__b", json!({}))]), done()];
    let w = world(script, cap, jobs_ok(&[])).await;
    run(&w).await.unwrap();
    assert_eq!(rv.peak(), 2, "the siblings of the refused call overlapped");
    let rows = tool_rows(&w).await;
    assert_eq!(ids(&rows), vec!["c1", "c2", "c3"]);
    assert_eq!((rows[0].1.as_str(), rows[0].2), ("a-out", false));
    assert!(rows[1].2 && rows[1].1 != "a-out", "the refusal is an error result: {:?}", rows[1]);
    assert_eq!((rows[2].1.as_str(), rows[2].2), ("b-out", false));
    assert_eq!(w.cap.calls().iter().filter(|c| c.2 == "a").count(), 1, "the refused call was never dispatched");
}

/// `n = 2` with four opted-in calls: never more than two in flight, and two really are.
/// Mutation that must make this fail: ignore `concurrency` in `drive_parallel_segment`'s admission rule (peak becomes 3 or 4).
#[tokio::test]
async fn the_concurrency_bound_is_per_turn_and_exact() {
    let rv = rv(2);
    let cap = echo_cap(&["a", "b", "c", "boom"])
        .with_delay(ECHO, SPREAD)
        .with_rendezvous("a", rv.clone())
        .with_rendezvous("b", rv.clone())
        .with_rendezvous("c", rv.clone())
        .with_rendezvous("boom", rv.clone());
    let script = vec![
        batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({})), call("c3", "echo__c", json!({})), call("c4", "echo__boom", json!({}))]),
        done(),
    ];
    let w = world_with(script, cap, jobs_ok(&[]), |d, _| {
        d.turn_control = Arc::new(TurnControl::default().with_tool_concurrency(2));
    })
    .await;
    run(&w).await.unwrap();
    assert_eq!(rv.peak(), 2, "n = 2 admits a third call only when one of the first two has been yielded");
    assert_eq!(ids(&tool_rows(&w).await), vec!["c1", "c2", "c3", "c4"]);
}

/// A slow persist (a trigger that sleeps on each `tool` row) pauses the siblings (R2a) but never reorders or loses a row.
#[tokio::test]
async fn a_slow_persist_does_not_break_ordering() {
    let rv = rv(3);
    let cap = finish_in_reverse(echo_cap(&["a", "b", "c"]).with_rendezvous("a", rv.clone()).with_rendezvous("b", rv.clone()).with_rendezvous("c", rv.clone()));
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({})), call("c3", "echo__c", json!({}))]), done()];
    let w = world(script, cap, jobs_ok(&[])).await;
    sqlx::query("CREATE FUNCTION slow_tool_row() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(0.3); RETURN NEW; END $$")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER slow_tool_row BEFORE INSERT ON message FOR EACH ROW WHEN (NEW.role = 'tool') EXECUTE FUNCTION slow_tool_row()")
        .execute(&w.pool)
        .await
        .unwrap();
    run(&w).await.unwrap();
    assert_eq!(rv.peak(), 3);
    assert_eq!(tool_rows(&w).await.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["a-out", "b-out", "c-out"]);
}

/// M2: a pool of two connections with `n = 2` and parked siblings: the turn completes (or ends in a turn error at the acquire
/// timeout); it never hangs. `run`'s own bound turns a hang into a failure.
#[tokio::test]
async fn a_pool_of_two_connections_with_n_two_does_not_deadlock() {
    let rv = rv(2);
    let cap = a_after_b(echo_cap(&["a", "b", "c"]).with_rendezvous("a", rv.clone()).with_rendezvous("b", rv.clone()))
        .with_delay(ECHO, Duration::from_millis(50));
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({})), call("c3", "echo__c", json!({}))]), done()];
    let (pool, g) = kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(2).acquire_timeout(Duration::from_secs(5))).await;
    let w = world_in(pool, g, script, cap, jobs_ok(&[]), |d, _| {
        d.turn_control = Arc::new(TurnControl::default().with_tool_concurrency(2));
    })
    .await;
    let outcome = run(&w).await;
    let rows = tool_rows(&w).await;
    assert!(
        outcome.is_ok() && rows.len() == 3 || w.sink.last_end().error.is_some(),
        "either the turn completed with all rows or it ended in a turn error: {outcome:?} {rows:?}"
    );
    if outcome.is_ok() && w.sink.last_end().error.is_none() {
        assert_eq!(rows.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["a-out", "b-out", "c-out"]);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Stop {
    Cancel,
    Deadline,
}

/// Cancel and deadline: both calls are provably in flight, the turn is stopped, every unanswered `tool_use` gets the reconcile text
/// exactly once, and the dropped calls' futures were cancelled in the fakes.
async fn stopped_mid_run(stop: Stop) {
    let rv = Arc::new(Rendezvous::new(2, Duration::from_secs(20)));
    let held = Arc::new(Gate::new()); // never opened: both calls stay in flight until the turn is stopped
    let cap = echo_cap(&["a", "b"])
        .with_rendezvous("a", rv.clone())
        .with_rendezvous("b", rv.clone())
        .with_wait_for("a", held.clone())
        .with_wait_for("b", held.clone());
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({}))]), done()];
    // The deadline runs from the turn's start; 6 s leaves start-up far behind, and `until` below proves both calls were in flight
    // before it could fire (if start-up ever took 6 s the `until` or the peak assertion would fail, not pass vacuously).
    let w = world_with(script, cap, jobs_ok(&[]), move |d, _| {
        if stop == Stop::Deadline {
            d.turn_control = Arc::new(TurnControl::new(Duration::from_secs(6)));
        }
    })
    .await;
    let r = spawn_turn(&w).await;
    until("both calls to be in flight", || rv.in_flight() == 2).await;
    if stop == Stop::Cancel {
        let report = w.deps.turn_control.cancel_for_owner(&key(), &Owner::new(w.alice, NATIVE), Canceller::Principal(w.alice));
        assert!(report.running);
    }
    finish(r).await;
    assert_eq!(rv.peak(), 2, "positive control: both were in flight");
    assert_eq!(rv.cancelled(), 2, "dropping the body dropped both in-flight calls");
    assert_eq!(rv.in_flight(), 0);
    assert_eq!(
        tool_rows(&w).await,
        vec![
            ("c1".to_string(), TOOL_CALL_INTERRUPTED_MESSAGE.to_string(), true),
            ("c2".to_string(), TOOL_CALL_INTERRUPTED_MESSAGE.to_string(), true),
        ],
        "one reconcile row per unanswered id, no duplicates"
    );
}

#[tokio::test]
async fn cancel_mid_run_reconciles() {
    stopped_mid_run(Stop::Cancel).await;
}

#[tokio::test]
async fn the_deadline_mid_run_reconciles() {
    stopped_mid_run(Stop::Deadline).await;
}

/// F5: a cancel with a mixed batch. `c1` finished and was persisted before the cancel (its real row is kept, not overwritten), `c2` is
/// held in flight, `c3` finished but is not yet yielded (it sits behind `c2` in call order). `c2` and `c3` get the reconcile text. The
/// notice `c3`'s result guard queued survives the cancel (spec I4: accepted behaviour).
#[tokio::test]
async fn cancel_keeps_a_persisted_result_and_reconciles_the_rest() {
    const RES: &str = "kubeclaw.on_tool_result";
    let (done_a, done_c, guard, rvb) = (tracker(), tracker(), tracker(), rv(1));
    let held = Arc::new(Gate::new());
    let cap = echo_cap(&["a", "b", "c"])
        .with_rendezvous("a", done_a.clone())
        .with_rendezvous("b", rvb.clone())
        .with_rendezvous("c", done_c.clone())
        .with_wait_for("b", held.clone())
        .with_endpoint_answer("http://nf.test/mcp", RES, text_result(""), None)
        .with_notice_per_tool_use("http://nf.test/mcp", RES, "seen-")
        .with_notice_only_for(&["c3"])
        .with_rendezvous(RES, guard.clone());
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({})), call("c3", "echo__c", json!({}))]), done()];
    let w = world(script, cap, jobs_ok(&[])).await;
    seed_guard(&w, "nf", RES).await;
    let r = spawn_turn(&w).await;
    // c1 and c3 were each entered and finished, and both result guards ran (b's did not: it is held)
    until("a, c and both result guards to finish", || {
        done_a.entry_levels().len() == 1
            && done_c.entry_levels().len() == 1
            && guard.entry_levels().len() == 2
            && guard.in_flight() == 0
            && done_a.in_flight() == 0
            && done_c.in_flight() == 0
    })
    .await;
    tokio::time::timeout(Duration::from_secs(20), async {
        while tool_rows(&w).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("c1 was persisted");
    // the guard's answer is parsed into a notice right after its fake returns; let that and c3's future finish
    tokio::time::sleep(Duration::from_millis(300)).await;
    let report = w.deps.turn_control.cancel_for_owner(&key(), &Owner::new(w.alice, NATIVE), Canceller::Principal(w.alice));
    assert!(report.running);
    finish(r).await;
    assert_eq!((rvb.cancelled(), rvb.in_flight()), (1, 0), "b, held in flight, was dropped by the cancel");
    assert_eq!(
        tool_rows(&w).await,
        vec![
            ("c1".to_string(), "a-out".to_string(), false),
            ("c2".to_string(), TOOL_CALL_INTERRUPTED_MESSAGE.to_string(), true),
            ("c3".to_string(), TOOL_CALL_INTERRUPTED_MESSAGE.to_string(), true),
        ],
        "c1's real row is kept; the held and the finished-but-unyielded call get the reconcile text"
    );
    let queued: Vec<String> = sqlx::query_scalar("SELECT text FROM hook_notice ORDER BY capability").fetch_all(&w.pool).await.unwrap();
    assert_eq!(queued, vec!["seen-c3".to_string()], "I4: the notice of the finished call survives the cancel");
}

/// R1a: two overlapping calls that each start a task: both tasks exist, each `tool_result` carries its own handle, rows in call order.
#[tokio::test]
async fn two_parallel_calls_that_start_tasks_each_get_their_own_handle() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = common::task_world(&pool, json!({"tasks": true}), true).await;
    sqlx::query(r#"UPDATE capability_manifest SET parallel_tools = '["ta","tb"]'::jsonb WHERE name = 'echo'"#).execute(&pool).await.unwrap();
    let rv = rv(2);
    let started = |text: &str| CallResult { content: json!([{"type": "text", "text": text}]), is_error: false, structured_content: None };
    let cap = Arc::new(
        FakeCapability::new(
            vec![echo_tool("ta"), echo_tool("tb")],
            std::collections::HashMap::from([("ta".to_string(), started("first started")), ("tb".to_string(), started("second started"))]),
        )
        .with_meta("ta", common::slow_task_meta("pt-1", 3600, "first"))
        .with_meta("tb", common::slow_task_meta("pt-2", 3600, "second"))
        .with_rendezvous("ta", rv.clone())
        .with_rendezvous("tb", rv.clone()),
    );
    let llm = Arc::new(FakeLlm::scripted(vec![batch(vec![call("c1", "echo__ta", json!({})), call("c2", "echo__tb", json!({}))]), done()]));
    let deps = rich_deps(pool.clone(), llm, cap, Arc::new(RecordingSink::default()));
    let ctx = turn_ctx(&pool, t.principal, CHAN, "c1").await;
    tokio::time::timeout(HANG, run_turn(&deps, ctx, Some("go".into()), Vec::new())).await.expect("hung").unwrap();
    assert_eq!(rv.peak(), 2, "the two task-starting calls overlapped");
    let ids_by_external: Vec<(String, String)> = sqlx::query_as("SELECT external_id, id::text FROM task WHERE capability = 'echo' ORDER BY external_id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(ids_by_external.len(), 2, "both tasks exist");
    let rows: Vec<String> = sqlx::query_scalar("SELECT content::text FROM message WHERE role = 'tool' ORDER BY id").fetch_all(&pool).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].contains("first started") && rows[0].contains(&ids_by_external[0].1), "call 1 carries its own handle: {}", rows[0]);
    assert!(rows[1].contains("second started") && rows[1].contains(&ids_by_external[1].1), "call 2 carries its own handle: {}", rows[1]);
}

/// R3a: when a call fails, the notices of its batch produced by LATER calls are dropped (they belong to results the model will never
/// see). The guard `nf` notifies only on `c3`'s result. `c3` has FINISHED (its result guard ran and queued the notice) but is not yet
/// yielded when `c2`, ahead of it in call order, cannot be persisted: `c2` is held on a gate the test opens only after c3's guard ran.
/// Control: without a failure the notice is queued.
/// Mutation that must make this fail: delete the `drop_notices_after` call in `end_batch_on_failure`.
#[tokio::test]
async fn a_failure_drops_the_notices_of_later_calls_of_its_batch() {
    const RES: &str = "kubeclaw.on_tool_result";
    for fail in [false, true] {
        let (rv, guard) = (rv(3), tracker());
        let b_gate = Arc::new(Gate::new());
        let cap = echo_cap(&["a", "b", "c"])
            .with_rendezvous("a", rv.clone())
            .with_rendezvous("b", rv.clone())
            .with_rendezvous("c", rv.clone())
            .with_wait_for("b", b_gate.clone())
            .with_endpoint_answer("http://nf.test/mcp", RES, text_result(""), None)
            .with_notice_per_tool_use("http://nf.test/mcp", RES, "seen-")
            .with_notice_only_for(&["c3"])
            .with_rendezvous(RES, guard.clone());
        let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({})), call("c3", "echo__c", json!({}))]), done()];
        let w = world(script, cap, jobs_ok(&[])).await;
        seed_guard(&w, "nf", RES).await;
        if fail {
            inject_persist_fault(&w.pool, "c2").await;
        }
        let r = spawn_turn(&w).await;
        // the result guards of a and c ran (b's is behind its gate); then c's notice is queued while c2 is still unyielded
        until("the guards of c1 and c3 to finish", || guard.entry_levels().len() == 2 && guard.in_flight() == 0).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        b_gate.open();
        let _ = tokio::time::timeout(HANG, r.handle).await.expect("turn hung");
        assert_eq!(rv.peak(), 3, "fail={fail}: positive control, all three calls were dispatched");
        let queued: Vec<String> = sqlx::query_scalar("SELECT text FROM hook_notice ORDER BY capability").fetch_all(&w.pool).await.unwrap();
        if fail {
            assert!(queued.is_empty(), "c3's notice is above the failing call c2 and was dropped: {queued:?}");
        } else {
            assert_eq!(queued, vec!["seen-c3".to_string()], "without a failure the notice is queued");
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// A guard-asked call inside a parallel segment (docs/specs/2026-11-12-v2-tool-call-ask.md 3, D9)
// ---------------------------------------------------------------------------------------------------------------------------------

const CALLH: &str = "kubeclaw.on_tool_call";
const GA: &str = "http://ga.test/mcp";

/// `echo` (a, b, c parallel) plus the guard `ga`, which asks about every call.
async fn asking_world(script: Vec<Vec<StreamEvent>>, cap: FakeCapability, sink: Arc<PromptSink>) -> W {
    let cap = cap.with_endpoint_answer(GA, CALLH, text_result(""), Some(json!({"kubeclaw/verdict": "ask"})));
    let w = world_with(script, cap, jobs_ok(&[]), move |d, _| d.outbound = sink).await;
    seed_guard(&w, "ga", CALLH).await;
    w
}

fn approve_code(prompt: &str) -> String {
    prompt.split("/approve ").nth(1).expect("an approve line")[..6].to_string()
}

fn echo_calls(w: &W, tool: &str) -> usize {
    w.cap.calls().iter().filter(|c| c.2 == tool).count()
}

/// The calls of a segment are admitted in call order: `a` is approved and runs (held open) while the prompt for `b` is pending, and the
/// prompt for `c` waits for `b`'s admission. `c` opens the gate `a` waits on, so the turn only finishes if `a` was really in flight
/// during `b`'s prompt. The three rows are in call order.
#[tokio::test]
async fn an_asked_call_in_a_parallel_segment_prompts_while_admitted_siblings_run() {
    let g = Arc::new(Gate::new());
    let cap = echo_cap(&["a", "b", "c"]).with_wait_for("a", g.clone()).with_opens("c", g);
    let sink = Arc::new(PromptSink::default());
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({})), call("c3", "echo__c", json!({}))]), done()];
    let w = asking_world(script, cap, sink.clone()).await;
    let r = spawn_turn(&w).await;
    let decide_n = |n: usize| {
        let (w, sink) = (&w, sink.clone());
        async move {
            until("a prompt", || sink.prompts.lock().unwrap().len() >= n).await;
            let text = sink.prompts.lock().unwrap()[n - 1].clone();
            assert!(text.contains("approval requested by guard ga"), "{text}");
            w.deps.turn_control.approvals().decide(&key(), &Owner::new(w.alice, NATIVE), &approve_code(&text), Decision::Approve).expect("the owner approves");
        }
    };
    decide_n(1).await;
    until("a to be in flight", || echo_calls(&w, "a") == 1).await;
    until("the prompt for b", || sink.prompts.lock().unwrap().len() == 2).await;
    assert_eq!((echo_calls(&w, "a"), echo_calls(&w, "b"), echo_calls(&w, "c")), (1, 0, 0), "a runs, held, while b's prompt is pending");
    assert!(tool_rows(&w).await.is_empty());
    decide_n(2).await;
    decide_n(3).await;
    finish(r).await;
    assert_eq!(sink.prompts.lock().unwrap().len(), 3, "one prompt per asked call");
    assert_eq!(tool_rows(&w).await.iter().map(|r| (r.0.as_str(), r.1.as_str())).collect::<Vec<_>>(), vec![("c1", "a-out"), ("c2", "b-out"), ("c3", "c-out")]);
}

/// A cancel while an asked call of a segment awaits its approval leaves no pending approval for the slot, and every call still gets its
/// reconcile row.
#[tokio::test]
async fn cancel_while_an_asked_call_is_pending_in_a_segment_leaves_no_pending_approval() {
    let sink = Arc::new(PromptSink::default());
    let script = vec![batch(vec![call("c1", "echo__a", json!({})), call("c2", "echo__b", json!({}))]), done()];
    let w = asking_world(script, echo_cap(&["a", "b"]), sink.clone()).await;
    let r = spawn_turn(&w).await;
    until("the approval prompt", || !sink.prompts.lock().unwrap().is_empty()).await;
    assert!(w.deps.turn_control.approvals().pending(&key()), "positive control: the prompt is pending");
    let report = w.deps.turn_control.cancel_for_owner(&key(), &Owner::new(w.alice, NATIVE), Canceller::Principal(w.alice));
    assert!(report.running);
    finish(r).await;
    assert!(!w.deps.turn_control.approvals().pending(&key()), "the cancel dropped the pending approval");
    assert_eq!(echo_calls(&w, "a") + echo_calls(&w, "b"), 0, "nothing ran");
    assert_eq!(ids(&tool_rows(&w).await), vec!["c1", "c2"]);
}
