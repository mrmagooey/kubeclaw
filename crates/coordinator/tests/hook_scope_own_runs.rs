//! Hook scope `own_runs` across every call path (docs/specs/2026-12-29-v2-hook-scope-own-runs.md sections 4 and 8.2): real Postgres,
//! the real turn loop, agent pass, scheduler, task delivery, `POST /v1/tool-calls` and `/mcp` gateway, a scripted model and a
//! `FakeCapability` answering every capability endpoint. The world is the background-run harness: alice, conversation `c1` on `chan-1`,
//! capability `echo` with a running task; `echo` starts the runs and is also the `own_runs` guard. A guard request is counted from the
//! fake's own request log, an authorization from `authz_audit`.

mod common;

use common::cbr_world::*;
use common::{grant_both, grant_role, result_text, turn_ctx};
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use kubeclaw_coordinator::capability::fake::Responded;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::StreamEvent;
use kubeclaw_coordinator::turn::hooks::{
    tool_call_refused_by, tool_call_refused_unavailable, withheld_unavailable,
};
use kubeclaw_coordinator::turn::run_turn;
use kubeclaw_coordinator::turn::sandbox::SANDBOX_EXEC_TOOL;
use kubeclaw_coordinator::{CallResult, FakeCapability};
use kubeclaw_store::agent_profile::{self, AgentProfile};
use kubeclaw_store::sandbox::SandboxManifest;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const CALL_HOOK: &str = "kubeclaw.on_tool_call";
const RESULT_HOOK: &str = "kubeclaw.on_tool_result";
/// `echo`'s endpoint (`task_world`): the capability that starts the runs and the `own_runs` guard under test.
const ECHO: &str = "http://echo.test/mcp";
/// A capability with the tool `say`, called from inside runs and nested from `/mcp`.
const KIT: &str = "http://kit.test/mcp";
/// The `granted` control guard (granted to alice), and the guards the other cases use.
const GG: &str = "http://gg.test/mcp";
const GUARD: &str = "http://guard.test/mcp";
const GA: &str = "http://ga.test/mcp";
const BOX_IMAGE: &str =
    "registry.example/box@sha256:0000000000000000000000000000000000000000000000000000000000000000";

// ------------------------------------------------------------------------------------------------ the harness

fn text(t: &str) -> CallResult {
    CallResult {
        content: json!([{"type": "text", "text": t}]),
        is_error: false,
        structured_content: None,
    }
}

fn hook_ok() -> CallResult {
    CallResult {
        content: json!([]),
        is_error: false,
        structured_content: None,
    }
}

/// Every capability lists the tool `say` (answering `said`); `endpoints` each answer both tool hooks with no verdict.
fn fake(endpoints: &[&str]) -> FakeCapability {
    let mut cap = FakeCapability::new(
        vec![common::tool("say")],
        HashMap::from([("say".to_string(), text("said"))]),
    );
    for e in endpoints {
        cap = cap
            .with_endpoint_answer(e, CALL_HOOK, hook_ok(), None)
            .with_endpoint_answer(e, RESULT_HOOK, hook_ok(), None);
    }
    cap
}

fn job_ok(t: &str) -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": t}], "isError": false}))
}

/// The tool runner: `plain` and `plain2` answer `ok`, the in-line background tool `slowbg` answers `slow-ok`, the sandbox `box1`
/// answers `sandbox-out`.
fn jobs() -> Arc<FakeJobRunner> {
    Arc::new(FakeJobRunner::new(HashMap::from([
        ("plain".to_string(), job_ok("ok")),
        ("plain2".to_string(), job_ok("ok2")),
        ("slowbg".to_string(), job_ok("slow-ok")),
        (
            "sandbox-box1".to_string(),
            JobResult::Ok(json!({
                "content": [{"type": "text", "text": "sandbox-out"}],
                "isError": false,
                "_meta": {"kubeclaw/exec": {"exit_code": 0, "signal": null, "timed_out": false, "stdout_truncated": false, "duration_ms": 5}},
            })),
        ),
    ])))
}

/// A world whose model answers `events` in request order and whose capabilities are `cap`.
async fn world_of(events: Vec<Vec<StreamEvent>>, cap: FakeCapability) -> W {
    world_opts(Opts {
        events,
        cap: Some(cap),
        jobs: Some(jobs()),
        ..Opts::default()
    })
    .await
}

/// Declares both tool hooks on `name` with `scope`.
async fn set_tool_hooks(pool: &PgPool, name: &str, scope: &str) {
    let entry = json!({"scope": scope});
    sqlx::query("UPDATE capability_manifest SET hooks = $2, hook_config = $3 WHERE name = $1")
        .bind(name)
        .bind(vec![CALL_HOOK.to_string(), RESULT_HOOK.to_string()])
        .bind(json!({CALL_HOOK: entry.clone(), RESULT_HOOK: entry}))
        .execute(pool)
        .await
        .unwrap();
}

/// A capability `name` at `endpoint` declaring both tool hooks with `scope`, granted to alice on `chan-1` when `granted`.
async fn seed_guard(w: &W, name: &str, endpoint: &str, scope: &str, granted: bool) {
    common::seed_capability(&w.pool, name, endpoint, &[]).await;
    set_tool_hooks(&w.pool, name, scope).await;
    if granted {
        grant_both(&w.pool, &w.alice, "chan-1", &format!("capability:{name}")).await;
    }
}

/// `echo`, the run starter, becomes an `own_runs` guard of both tool hooks.
async fn echo_own_runs(w: &W) {
    set_tool_hooks(&w.pool, "echo", "own_runs").await;
}

/// A registry tool `name`, granted to alice on `chan-1`.
async fn tool(w: &W, name: &str) {
    common::insert_tool(&w.pool, name).await;
    grant_both(&w.pool, &w.alice, "chan-1", &format!("tool:{name}")).await;
}

/// One hook request a guard received: which hook, and its arguments.
#[derive(Debug, Clone)]
struct Seen {
    hook: &'static str,
    args: Value,
}

/// Every hook request made to `endpoint`, in order (a result request carries `is_error`, a call request never does).
fn seen(cap: &FakeCapability, endpoint: &str) -> Vec<Seen> {
    cap.arguments()
        .into_iter()
        .filter(|(e, a)| e == endpoint && a.get("turn_kind").is_some())
        .map(|(_, args)| Seen {
            hook: if args.get("is_error").is_some() {
                RESULT_HOOK
            } else {
                CALL_HOOK
            },
            args,
        })
        .collect()
}

/// `(call requests, result requests)` `endpoint` received for the tool `tool`.
fn seen_for(cap: &FakeCapability, endpoint: &str, tool: &str) -> (usize, usize) {
    let s: Vec<Seen> = seen(cap, endpoint)
        .into_iter()
        .filter(|s| s.args["tool"] == tool)
        .collect();
    (
        s.iter().filter(|s| s.hook == CALL_HOOK).count(),
        s.iter().filter(|s| s.hook == RESULT_HOOK).count(),
    )
}

/// The `authz_audit` rows for `resource`: `(verdict, agent_run_id)`.
async fn authz(pool: &PgPool, resource: &str) -> Vec<(String, Option<Uuid>)> {
    sqlx::query_as("SELECT verdict, agent_run_id FROM authz_audit WHERE resource = $1 ORDER BY id")
        .bind(resource)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Runs `drive` with model request `n` and later held until the audit is read: by then the run (or turn) whose first request is `n`
/// has listed its tools, which authorizes every capability it lists. The `resource` rows written after that point are the guard phase's
/// own (`(verdict, agent_run_id)`).
async fn guard_phase_rows<F>(
    w: &W,
    n: usize,
    resource: &str,
    drive: F,
) -> Vec<(String, Option<Uuid>)>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    w.gate.hold_from(n);
    let task = tokio::spawn(drive);
    w.gate.wait_entered(n).await;
    let base = max_audit_id(&w.pool).await;
    w.gate.release();
    tokio::time::timeout(WAIT, task)
        .await
        .expect("the drive must not hang")
        .expect("the drive");
    rows_after(&w.pool, resource, base).await
}

async fn max_audit_id(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT COALESCE(max(id), 0) FROM authz_audit")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The `resource` rows written after row `base`: `(verdict, agent_run_id)`.
async fn rows_after(pool: &PgPool, resource: &str, base: i64) -> Vec<(String, Option<Uuid>)> {
    sqlx::query_as(
        "SELECT verdict, agent_run_id FROM authz_audit WHERE resource = $1 AND id > $2 ORDER BY id",
    )
    .bind(resource)
    .bind(base)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The pending runs started and drained (the agent pass, then every run to its end), as a future `guard_phase_rows` can own.
fn drain(w: &W) -> impl std::future::Future<Output = ()> + Send + 'static {
    let deps = w.deps.clone();
    async move {
        kubeclaw_coordinator::task::agent_pass(&deps).await;
        deps.background.wait_agents_idle().await;
    }
}

/// One ordinary inbound turn of alice in `c1`, then the runs it started drained, as a future `guard_phase_rows` can own.
async fn turn_then_drain(w: &W) -> impl std::future::Future<Output = ()> + Send + 'static {
    let deps = w.deps.clone();
    let ctx = turn_ctx(&w.pool, w.alice, "chan-1", "c1").await;
    let runs = drain(w);
    async move {
        run_turn(&deps, ctx, Some("hi".into()), Vec::new())
            .await
            .expect("run_turn");
        runs.await;
    }
}

/// One ordinary inbound turn of alice in `c1`.
async fn turn(w: &W) {
    let ctx = turn_ctx(&w.pool, w.alice, "chan-1", "c1").await;
    tokio::time::timeout(WAIT, run_turn(&w.deps, ctx, Some("hi".into()), Vec::new()))
        .await
        .expect("the turn must not hang")
        .expect("run_turn");
}

fn call(id: &str, name: &str) -> Vec<StreamEvent> {
    common::tool_call(id, name, json!({}))
}

/// The text the model was handed for the call `id` (in the last request that answers it).
fn answer(w: &W, id: &str) -> String {
    let reqs = w.llm.requests();
    let req = reqs
        .iter()
        .rev()
        .find(|r| {
            r.messages
                .iter()
                .flat_map(|m| m.content.as_array().into_iter().flatten())
                .any(|b| b["tool_use_id"] == id)
        })
        .unwrap_or_else(|| panic!("no request answers {id}"));
    result_text(req, id)
}

fn profile(name: &str, tools: &[&str]) -> AgentProfile {
    AgentProfile {
        name: name.into(),
        tools: tools.iter().map(|t| t.to_string()).collect(),
        ..general()
    }
}

/// An echo-started background run of `profile` (approvals opted in, so the sandbox may be offered); its run id.
async fn echo_run(w: &W, profile: &str) -> Uuid {
    let mut r = request(w, "scan");
    r.profile = profile.into();
    r.approvals = true;
    started(start(w, r).await).run.row.id
}

// ------------------------------------------------------------------------------------------------ an own run

/// The world of an own run: the profile `ownrun` names a registry tool, the sandbox tool, a capability tool and an in-line background
/// tool; `echo` opts the profile in with approvals (the sandbox is offered only then) and alice holds every grant.
async fn own_run_world(events: Vec<Vec<StreamEvent>>, cap: FakeCapability) -> W {
    let w = world_opts(Opts {
        events,
        cap: Some(cap),
        jobs: Some(jobs()),
        sandbox_exec: true,
        limits: Some(kubeclaw_coordinator::turn::control::AgentRunLimits::default()),
        ..Opts::default()
    })
    .await;
    let tools = ["plain", SANDBOX_EXEC_TOOL, "kit__say", "slowbg"];
    agent_profile::put(&w.pool, &profile("ownrun", &tools))
        .await
        .unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", "agent:ownrun").await;
    set_uses(
        &w,
        json!({"tasks": true, "agents": ["general", {"profile": "ownrun", "approvals": true}]}),
    )
    .await;
    kubeclaw_store::sandbox::put(
        &w.pool,
        &SandboxManifest {
            name: "box1".into(),
            image: BOX_IMAGE.into(),
            description: "the box1 sandbox".into(),
            commands: json!({"mode": "any"}),
            network: "none".into(),
            credentials: vec![],
            runtime_class: None,
            limits: json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256}),
            approval: "never".into(),
            warm: None,
            run_as: None,
            volumes: vec![],
            export: true,
        },
    )
    .await
    .unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", "sandbox:box1").await;
    common::seed_capability(&w.pool, "kit", KIT, &[]).await;
    grant_both(&w.pool, &w.alice, "chan-1", "capability:kit").await;
    common::insert_background_tool(&w.pool, "slowbg", 900, json!({})).await;
    grant_both(&w.pool, &w.alice, "chan-1", "tool:slowbg").await;
    w
}

/// The model of an own run: one call of each kind in turn, then the report.
fn own_run_script() -> Vec<Vec<StreamEvent>> {
    vec![
        call("x1", "plain"),
        common::tool_call(
            "x2",
            SANDBOX_EXEC_TOOL,
            json!({"sandbox": "box1", "argv": ["/bin/ls"]}),
        ),
        call("x3", "kit__say"),
        call("x4", "slowbg"),
        reply("REPORT"),
    ]
}

#[tokio::test]
async fn an_own_run_calls_both_hooks_for_sandbox_registry_and_capability_calls_with_the_run_id() {
    let w = own_run_world(own_run_script(), fake(&[ECHO])).await;
    echo_own_runs(&w).await;
    let run = echo_run(&w, "ownrun").await;
    let rows = guard_phase_rows(&w, 1, "capability:echo", drain(&w)).await;

    assert_eq!(
        [
            answer(&w, "x1"),
            answer(&w, "x2"),
            answer(&w, "x3"),
            answer(&w, "x4")
        ],
        ["ok", "sandbox-out", "said", "slow-ok"].map(String::from),
        "every inner call ran and its result reached the run"
    );
    for tool in ["plain", SANDBOX_EXEC_TOOL, "kit__say", "slowbg"] {
        assert_eq!(
            seen_for(&w.cap, ECHO, tool),
            (1, 1),
            "{tool}: one on_tool_call and one on_tool_result request"
        );
    }
    let requests = seen(&w.cap, ECHO);
    assert_eq!(
        requests.len(),
        8,
        "nothing else reached the guard: {requests:?}"
    );
    for s in &requests {
        assert_eq!(s.args["agent_started_via"], "capability:echo", "{s:?}");
        assert_eq!(s.args["turn_kind"], "agent_run", "{s:?}");
    }
    // The run id rides in the hook call's `_meta` (`kubeclaw/agent_run_id`).
    let hook_ctxs: Vec<_> = w
        .cap
        .contexts()
        .into_iter()
        .filter(|(t, _)| t == CALL_HOOK || t == RESULT_HOOK)
        .collect();
    assert_eq!(hook_ctxs.len(), 8, "{hook_ctxs:?}");
    for (hook, ctx) in &hook_ctxs {
        assert_eq!(
            ctx.agent_run_id.as_deref(),
            Some(run.to_string().as_str()),
            "{hook}"
        );
        assert_eq!(
            ctx.meta().unwrap()["kubeclaw/agent_run_id"],
            run.to_string(),
            "{hook}"
        );
    }
    // A matching row is a `granted` row: authorized once for the run, with the run's lineage.
    assert_eq!(rows, vec![("allow".to_string(), Some(run))]);
}

/// The guard's own tool inside a run it started: one request per phase, naming the capability and its tool in both, and the same
/// `kubeclaw/tool_use_id` joins them.
#[tokio::test]
async fn an_own_run_calls_both_hooks_for_the_guards_own_capability_tool_with_capability_and_raw_tool(
) {
    let w = world_of(
        vec![call("x1", "echo__say"), reply("REPORT")],
        fake(&[ECHO]),
    )
    .await;
    echo_own_runs(&w).await;
    agent_profile::put(&w.pool, &profile("ownecho", &["echo__say"]))
        .await
        .unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", "agent:ownecho").await;
    set_uses(&w, json!({"tasks": true, "agents": ["general", "ownecho"]})).await;
    echo_run(&w, "ownecho").await;
    drain(&w).await;

    assert_eq!(answer(&w, "x1"), "said");
    assert_eq!(seen_for(&w.cap, ECHO, "echo__say"), (1, 1));
    let s = seen(&w.cap, ECHO);
    let call = s
        .iter()
        .find(|s| s.hook == CALL_HOOK && s.args["tool"] == "echo__say")
        .unwrap();
    let result = s
        .iter()
        .find(|s| s.hook == RESULT_HOOK && s.args["tool"] == "echo__say")
        .unwrap();
    assert_eq!(
        result.args,
        json!({"tool": "echo__say", "source": "capability", "is_error": false, "turn_kind": "agent_run", "filtered": false,
               "capability": "echo", "raw_tool": "say", "agent_started_via": "capability:echo"})
    );
    assert_eq!(
        (&call.args["capability"], &call.args["raw_tool"]),
        (&result.args["capability"], &result.args["raw_tool"])
    );
    let ids: Vec<_> = w
        .cap
        .contexts()
        .into_iter()
        .filter(|(t, _)| t == CALL_HOOK || t == RESULT_HOOK)
        .map(|(_, ctx)| ctx.meta().unwrap()["kubeclaw/tool_use_id"].clone())
        .collect();
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert!(
        ids[0].is_string() && ids[0] == ids[1],
        "the same tool use id in both phases: {ids:?}"
    );
}

/// A matching run is still a `granted` row: the grant and the channel ceiling decide. Without either, nothing is dialled and no allow
/// row for `capability:echo` is written; the control (both held) is called.
#[tokio::test]
async fn no_grant_and_a_ceiling_without_the_capability_call_nothing() {
    for case in ["granted", "no_user_grant", "no_ceiling"] {
        let w = world_of(vec![call("t1", "plain"), reply("REPORT")], fake(&[ECHO])).await;
        echo_own_runs(&w).await;
        let run = echo_run(&w, "general").await;
        match case {
            "no_user_grant" => revoke(&w, "user", "capability:echo").await,
            "no_ceiling" => revoke(&w, "channel_instance", "capability:echo").await,
            _ => {}
        }
        let rows = guard_phase_rows(&w, 1, "capability:echo", drain(&w)).await;
        assert_eq!(
            answer(&w, "t1"),
            "ok",
            "{case}: the call itself is not refused"
        );
        if case == "granted" {
            assert_eq!(seen_for(&w.cap, ECHO, "plain"), (1, 1), "control: called");
            assert_eq!(
                rows,
                vec![("allow".to_string(), Some(run))],
                "control: authorized once for the run"
            );
        } else {
            assert!(seen(&w.cap, ECHO).is_empty(), "{case}: no request");
            assert!(
                rows.iter().all(|(v, _)| v != "allow"),
                "{case}: no allow row: {rows:?}"
            );
        }
    }
}

// ------------------------------------------------------------------------------------------------ runs that are not the guard's own

/// A run `echo` started is not `guard`'s own: `guard` (`own_runs`, granted) is never asked or authorized while `echo` (`own_runs`) is
/// called for the same calls. A run the model started (foreground through `kubeclaw/run_agent`, background through
/// `kubeclaw/start_agent`) is no capability's own: `echo` is never called, while the `granted` control `gg` is called for its inner call.
#[tokio::test]
async fn another_capabilitys_run_and_a_model_started_run_call_nothing() {
    // a run another capability started
    let w = world_of(
        vec![call("t1", "plain"), reply("REPORT")],
        fake(&[ECHO, GUARD]),
    )
    .await;
    echo_own_runs(&w).await;
    seed_guard(&w, "guard", GUARD, "own_runs", true).await;
    let run = echo_run(&w, "general").await;
    let base = max_audit_id(&w.pool).await;
    let guard_rows = guard_phase_rows(&w, 1, "capability:guard", drain(&w)).await;
    assert_eq!(answer(&w, "t1"), "ok");
    assert!(
        seen(&w.cap, GUARD).is_empty(),
        "guard is not called for echo's run: {:?}",
        seen(&w.cap, GUARD)
    );
    assert!(
        guard_rows.is_empty(),
        "and never authorized for it: {guard_rows:?}"
    );
    assert_eq!(
        seen_for(&w.cap, ECHO, "plain"),
        (1, 1),
        "control: echo is called for its own run"
    );
    // Both were listed for the run (one row each); echo alone was authorized again, as the run's guard.
    let of_run = |rows: Vec<(String, Option<Uuid>)>| {
        rows.into_iter().filter(|(_, r)| *r == Some(run)).count()
    };
    assert_eq!(
        of_run(rows_after(&w.pool, "capability:echo", base).await),
        2
    );
    assert_eq!(
        of_run(rows_after(&w.pool, "capability:guard", base).await),
        1
    );

    // model-started runs: foreground, then background
    for (start_tool, events) in [
        (
            "kubeclaw/run_agent",
            vec![
                common::tool_call(
                    "s1",
                    "kubeclaw/run_agent",
                    json!({"profile": "general", "task": "scan"}),
                ),
                call("t1", "plain"),
                reply("REPORT"),
                reply("done"),
            ],
        ),
        (
            "kubeclaw/start_agent",
            vec![
                common::tool_call(
                    "s1",
                    "kubeclaw/start_agent",
                    json!({"profile": "general", "task": "scan"}),
                ),
                reply("started"),
                call("t1", "plain"),
                reply("REPORT"),
            ],
        ),
    ] {
        let w = world_of(events, fake(&[ECHO, GG])).await;
        grant_both(&w.pool, &w.alice, "chan-1", &format!("tool:{start_tool}")).await;
        echo_own_runs(&w).await;
        seed_guard(&w, "gg", GG, "granted", true).await;
        // The run's first model request is the second (foreground: the turn's first asks for it) or the third (background: the turn
        // ends first).
        let first = if start_tool == "kubeclaw/run_agent" {
            2
        } else {
            3
        };
        let drive = turn_then_drain(&w).await;
        let echo_rows = guard_phase_rows(&w, first, "capability:echo", drive).await;
        let run: Uuid = sqlx::query_scalar("SELECT id FROM agent_run")
            .fetch_one(&w.pool)
            .await
            .unwrap();
        let (status, started_by): (String, String) =
            sqlx::query_as("SELECT status, started_by FROM agent_run WHERE id = $1")
                .bind(run)
                .fetch_one(&w.pool)
                .await
                .unwrap();
        assert_eq!(status, "completed", "{start_tool}");
        assert_eq!(started_by, "model", "{start_tool}: a model-started run");
        assert_eq!(
            answer(&w, "t1"),
            "ok",
            "{start_tool}: the run's inner call ran"
        );
        assert!(
            seen(&w.cap, ECHO).is_empty(),
            "{start_tool}: echo is never called: {:?}",
            seen(&w.cap, ECHO)
        );
        assert!(
            echo_rows.is_empty(),
            "{start_tool}: and never authorized: {echo_rows:?}"
        );
        let gg: Vec<Seen> = seen(&w.cap, GG)
            .into_iter()
            .filter(|s| s.args["tool"] == "plain")
            .collect();
        assert_eq!(
            gg.len(),
            2,
            "{start_tool}: control: gg is called for the run's inner call: {gg:?}"
        );
        assert!(
            gg.iter()
                .all(|s| s.args["turn_kind"] == "agent_run"
                    && s.args.get("agent_started_via").is_none()),
            "{gg:?}"
        );
    }
}

// ------------------------------------------------------------------------------------------------ turns and direct calls

/// The `authz_audit` rows `drive` writes for `capability:echo`, `capability:gg` and `capability:twin`. `twin` is granted like the others
/// and declares no hook, so it is authorized exactly where every capability is (each turn lists its tools): `echo` must match it, and
/// the `granted` control `gg` exceed it by its guard authorization.
async fn rows_by_capability(
    w: &W,
    drive: impl std::future::Future<Output = ()>,
) -> (usize, usize, usize) {
    let base = max_audit_id(&w.pool).await;
    tokio::time::timeout(WAIT, drive)
        .await
        .expect("the drive must not hang");
    let n = |r: Vec<(String, Option<Uuid>)>| r.len();
    (
        n(rows_after(&w.pool, "capability:echo", base).await),
        n(rows_after(&w.pool, "capability:gg", base).await),
        n(rows_after(&w.pool, "capability:twin", base).await),
    )
}

/// An ordinary inbound turn, a scheduled turn (the scheduler's own fire) and a task follow-up turn (task delivery of a completed task)
/// each call `plain`: none is any capability's run, so the `own_runs` guard `echo` is never called or authorized, while the `granted`
/// control `gg` is called for each call. `POST /v1/tool-calls` likewise (its own world: the direct-call model and the API channel).
#[tokio::test]
async fn ordinary_scheduled_and_follow_up_turns_and_tool_call_api_call_nothing() {
    let events = vec![
        call("i1", "plain"),
        reply("one"),
        call("s1", "plain"),
        reply("two"),
        call("f1", "plain"),
        reply("three"),
    ];
    let w = world_of(events, fake(&[ECHO, GG])).await;
    echo_own_runs(&w).await;
    seed_guard(&w, "gg", GG, "granted", true).await;
    for name in ["twin", "kit"] {
        common::seed_capability(&w.pool, name, &format!("http://{name}.test/mcp"), &[]).await;
        grant_both(&w.pool, &w.alice, "chan-1", &format!("capability:{name}")).await;
    }

    // ordinary
    let ordinary = rows_by_capability(&w, turn(&w)).await;

    // scheduled: a due one-shot of alice's in `c1`, fired by the scheduler
    let id = kubeclaw_store::schedule::create_schedule(
        &w.pool,
        w.alice,
        "chan-1",
        "c1",
        "check",
        kubeclaw_store::schedule::Trigger::OneShot(chrono::Utc::now()),
    )
    .await
    .unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", &format!("schedule:{}", id.0)).await;
    let scheduled = rows_by_capability(&w, async {
        let fired = kubeclaw_coordinator::schedule::fire_due_schedules_and_wait(
            &w.deps,
            chrono::Utc::now() + chrono::Duration::seconds(1),
        )
        .await
        .unwrap();
        assert_eq!(
            fired,
            vec![(id, kubeclaw_coordinator::schedule::FireOutcome::Ran)]
        );
    })
    .await;

    // follow-up: a completed task of `kit` (not a guard, so delivery's own check of the task's capability is not counted) in `c1`,
    // delivered as a follow-up turn whose injected result and whose call `f1` both pass the result guards
    common::create_task_row(&w.pool, w.alice, "chan-1", "c1", "kit", "done-1", None).await;
    let done = kubeclaw_store::task::complete_task(
        &w.pool,
        "capability",
        "kit",
        "done-1",
        &json!([{"type": "text", "text": "result"}]),
        false,
        kubeclaw_store::task::ResultFiltered::None,
    )
    .await
    .unwrap();
    assert!(
        matches!(done, kubeclaw_store::task::CompleteOutcome::Completed(_)),
        "{done:?}"
    );
    let follow_up = rows_by_capability(&w, async {
        kubeclaw_coordinator::task::task_tick_and_wait(&w.deps).await;
    })
    .await;

    for (what, id, (echo, gg, twin)) in [
        ("ordinary", "i1", ordinary),
        ("scheduled", "s1", scheduled),
        ("follow-up", "f1", follow_up),
    ] {
        assert_eq!(answer(&w, id), "ok", "{what}: the call ran");
        assert!(twin >= 1, "{what}: the turn listed its tools");
        assert_eq!(
            echo, twin,
            "{what}: echo is authorized only where every capability is, never as a guard"
        );
        assert_eq!(
            gg,
            twin + 1,
            "{what}: control: gg is authorized once more, as the turn's guard"
        );
    }
    assert!(
        seen(&w.cap, ECHO).is_empty(),
        "echo is never called: {:?}",
        seen(&w.cap, ECHO)
    );
    let gg: Vec<(&str, Value, Value)> = seen(&w.cap, GG)
        .into_iter()
        .map(|s| (s.hook, s.args["tool"].clone(), s.args["turn_kind"].clone()))
        .collect();
    assert_eq!(
        gg,
        [
            (CALL_HOOK, json!("plain"), json!("inbound")),
            (RESULT_HOOK, json!("plain"), json!("inbound")),
            (CALL_HOOK, json!("plain"), json!("scheduled")),
            (RESULT_HOOK, json!("plain"), json!("scheduled")),
            (RESULT_HOOK, json!("kit"), json!("task_result")),
            (CALL_HOOK, json!("plain"), json!("task_result")),
            (RESULT_HOOK, json!("plain"), json!("task_result")),
        ],
        "control: gg judged every call and result of the three turns"
    );

    tool_call_api_calls_nothing().await;
}

/// `POST /v1/tool-calls` by alice runs `plain` with no model: `echo` (`own_runs`) is never called or authorized, the `granted` control
/// `gg` is.
async fn tool_call_api_calls_nothing() {
    let w = world_opts(Opts {
        cap: Some(fake(&[ECHO, GG])),
        jobs: Some(jobs()),
        direct: true,
        ..Opts::default()
    })
    .await;
    echo_own_runs(&w).await;
    seed_guard(&w, "gg", GG, "granted", false).await;
    kubeclaw_store::registry::ensure_api_channel(&w.pool)
        .await
        .unwrap();
    // One role with every resource the call needs, bound to alice and to the API channel and set as its ceiling.
    let role = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, 'api-runner')")
        .bind(role)
        .execute(&w.pool)
        .await
        .unwrap();
    for r in [
        "api:tool_calls",
        "tool:plain",
        "capability:gg",
        "capability:echo",
    ] {
        sqlx::query(
            "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)",
        )
        .bind(role)
        .bind(r)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    for (kind, subject) in [
        ("user", w.alice.0.to_string()),
        (
            "channel_instance",
            kubeclaw_store::registry::API_CHANNEL_INSTANCE.to_string(),
        ),
    ] {
        sqlx::query(
            "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)",
        )
        .bind(role)
        .bind(kind)
        .bind(subject)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE channel_instance SET ceiling_role = 'api-runner' WHERE id = $1")
        .bind(kubeclaw_store::registry::API_CHANNEL_INSTANCE)
        .execute(&w.pool)
        .await
        .unwrap();
    let starter = Arc::downgrade(
        &(w.launcher.clone() as Arc<dyn kubeclaw_coordinator::turn::agent::api::ApiRunStarter>),
    );
    let addr =
        common::spawn_admin_server_tuned(w.pool.clone(), w.deps.turn_control.clone(), move |s| {
            s.with_agent_run_api_enabled(true)
                .with_agent_run_api(starter)
        })
        .await;
    common::approvals_world::seed_password(&w.pool, w.alice).await;
    let token = common::http_login(addr, "alice", common::approvals_world::PASSWORD).await;
    let base = max_audit_id(&w.pool).await;
    let r = reqwest::Client::new()
        .post(format!("http://{addr}/v1/tool-calls"))
        .bearer_auth(&token)
        .json(&json!({"tool": "plain"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 202, "{}", r.text().await.unwrap());
    run_pending(&w).await;
    let started_by: Option<String> = sqlx::query_scalar("SELECT started_by FROM agent_run")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        started_by.as_deref(),
        Some("api"),
        "an API run: no capability started it"
    );
    assert!(
        seen(&w.cap, ECHO).is_empty(),
        "tool-call API: echo is never called: {:?}",
        seen(&w.cap, ECHO)
    );
    let (echo, gg) = (
        rows_after(&w.pool, "capability:echo", base).await,
        rows_after(&w.pool, "capability:gg", base).await,
    );
    assert_eq!(
        gg.len(),
        echo.len() + 1,
        "tool-call API: echo is authorized only where gg is, never as a guard: {echo:?} {gg:?}"
    );
    assert_eq!(
        seen_for(&w.cap, GG, "plain"),
        (1, 1),
        "tool-call API: control: gg judged the call"
    );
    // A call bound to one of alice's own `echo` tasks (docs/specs/2027-01-01-v2-task-bound-tool-calls.md) is still no run of `echo`:
    // its `own_runs` guard is never called, and the control judges it like any call.
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'task_call:echo')")
        .bind(role)
        .execute(&w.pool)
        .await
        .unwrap();
    let conv = match kubeclaw_store::conversation::create_api_conversation(
        &w.pool,
        kubeclaw_store::registry::API_CHANNEL_INSTANCE,
        "eng:own-runs",
        w.alice.0,
    )
    .await
    .unwrap()
    {
        kubeclaw_store::conversation::ApiConversation::Created(id) => id,
        other => panic!("{other:?}"),
    };
    let engagement = kubeclaw_store::task::NewTask {
        chain_depth: 0,
        source: "capability",
        id: None,
        global_cap: None,
        capability: "echo",
        external_id: "Eng-1",
        principal: w.alice,
        channel_instance: kubeclaw_store::registry::API_CHANNEL_INSTANCE,
        conversation_ref: "eng:own-runs",
        conversation_id: conv,
        origin_turn_id: "turn-1",
        description: "engagement",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
        scope_from: None,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
    };
    kubeclaw_store::task::create_task(&w.pool, &engagement)
        .await
        .unwrap();
    let r = reqwest::Client::new()
        .post(format!("http://{addr}/v1/tool-calls"))
        .bearer_auth(&token)
        .json(
            &json!({"tool": "plain", "bound_task": {"capability": "echo", "external_id": "Eng-1"}}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 202, "{}", r.text().await.unwrap());
    run_pending(&w).await;
    assert!(
        seen(&w.cap, ECHO).is_empty(),
        "a bound call: echo is never called: {:?}",
        seen(&w.cap, ECHO)
    );
    assert_eq!(
        seen_for(&w.cap, GG, "plain"),
        (2, 2),
        "a bound call: control: gg judged it"
    );
}

// ------------------------------------------------------------------------------------------------ nested /mcp calls

/// One `tools/call` of `kit__say` on the gateway with `token`: the status and the body.
async fn nested_call(h: &Http, token: &str) -> (u16, Value) {
    let r = reqwest::Client::new()
        .post(format!("{}/mcp", h.base))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "kit__say", "arguments": {}}}))
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

/// A nested `/mcp` call by the capability `caller` (`uses.capabilities = ["kit"]`) to `kit__say`, in user, task and service mode, made
/// while an echo-started run exists (the user-mode delegation even carries that run): no `/mcp` call is an inner call of a run, so the
/// `own_runs` guard `echo` is asked in neither the call phase nor the result phase, and never authorized. The `granted` control `gg` IS
/// called in both phases for the same call; the callee is dialled and the caller gets the callee's answer unchanged.
#[tokio::test]
async fn nested_mcp_calls_never_reach_an_own_runs_guard() {
    let w = world_of(vec![], fake(&[ECHO, GG])).await;
    echo_own_runs(&w).await;
    seed_guard(&w, "gg", GG, "granted", true).await;
    common::seed_capability_with_uses(
        &w.pool,
        "caller",
        "http://caller.test/mcp",
        json!({"capabilities": ["kit"]}),
    )
    .await;
    common::seed_capability(&w.pool, "kit", KIT, &[]).await;
    grant_both(&w.pool, &w.alice, "chan-1", "capability:kit").await;
    let svc = common::seed_service_principal(&w.pool, "caller").await;
    for resource in ["capability:kit", "capability:gg"] {
        grant_role(&w.pool, "user", &svc.0.to_string(), "invoke", resource).await;
    }
    let run = echo_run(&w, "general").await;
    let client: Arc<dyn kubeclaw_coordinator::CapabilityClient> = w.cap.clone();
    let h = serve(
        &w,
        move |s| {
            let s = s.with_capabilities(client).with_service_guards(true);
            // no rule: a nested result is shown as the callee answered it
            s.set_output_rules(kubeclaw_coordinator::output_rules::OutputRules::empty());
            s
        },
        true,
    )
    .await;

    let user = turn_token(&w, &h, "capability:caller", Some(run)).await;
    let task_row = common::create_task_row(
        &w.pool,
        w.alice,
        "chan-1",
        "c1",
        "caller",
        "caller-task",
        None,
    )
    .await;
    let task = common::task_token(&h.ring, &task_row, "caller", 0);
    let service = h
        .ring
        .mint_delegation(
            &DelegationClaims {
                tree: None,
                cid: None,
                agent_run: None,
                guard_hops: None,
                sub: svc.0.to_string(),
                via: "capability:caller".into(),
                mode: DelegationMode::Service,
                turn_id: None,
                channel_instance: None,
                conversation_ref: None,
                depth: 1,
                epoch: Some(0),
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(120),
        )
        .unwrap();

    for (mode, token) in [("user", user), ("task", task), ("service", service)] {
        let dials = |cap: &FakeCapability| {
            cap.calls()
                .iter()
                .filter(|(e, _, t)| e == KIT && t == "say")
                .count()
        };
        let (before_dials, before_gg) = (dials(&w.cap), seen(&w.cap, GG).len());
        let base = max_audit_id(&w.pool).await;
        let (status, body) = nested_call(&h, &token).await;
        assert_eq!(status, 200, "{mode}: {body}");
        assert_eq!(
            body["result"]["content"],
            json!([{"type": "text", "text": "said"}]),
            "{mode}: the callee's answer, unchanged: {body}"
        );
        assert_ne!(body["result"]["isError"], json!(true), "{mode}: {body}");
        assert_eq!(
            dials(&w.cap),
            before_dials + 1,
            "{mode}: the callee was dialled"
        );
        assert!(
            seen(&w.cap, ECHO).is_empty(),
            "{mode}: echo is never asked: {:?}",
            seen(&w.cap, ECHO)
        );
        assert!(
            rows_after(&w.pool, "capability:echo", base)
                .await
                .is_empty(),
            "{mode}: and never authorized"
        );
        let gg: Vec<(&str, Value)> = seen(&w.cap, GG)[before_gg..]
            .iter()
            .map(|s| (s.hook, s.args["turn_kind"].clone()))
            .collect();
        assert_eq!(
            gg,
            [
                (CALL_HOOK, json!("gateway")),
                (RESULT_HOOK, json!("gateway"))
            ],
            "{mode}: control: the granted guard judged the same call in both phases"
        );
    }
}

// ------------------------------------------------------------------------------------------------ verdicts inside an own run

/// `echo`'s hooks: `on_tool_call` denies `plain`, `on_tool_result` replaces the result of `plain2` with `REPLACED`; every other request
/// passes.
fn judging_echo() -> FakeCapability {
    fake(&[])
        .with_responder(
            ECHO,
            CALL_HOOK,
            Arc::new(|args: &Value, _| {
                Responded::meta(
                    (args["tool"] == "plain").then(|| json!({"kubeclaw/verdict": "deny"})),
                )
            }),
        )
        .with_responder(
            ECHO,
            RESULT_HOOK,
            Arc::new(|args: &Value, _| {
                if args["tool"] == "plain2" {
                    Responded {
                        result: text("REPLACED"),
                        ..Responded::meta(Some(json!({"kubeclaw/verdict": "replace"})))
                    }
                } else {
                    Responded::meta(None)
                }
            }),
        )
}

/// Inside its own run an `own_runs` guard judges like any guard: its deny refuses the call with the fixed text and its replace replaces
/// the result. The same guard never sees a bystander's call: alice's ordinary turn calls `plain` unjudged.
#[tokio::test]
async fn an_own_runs_guard_can_deny_and_replace_inside_its_own_run() {
    let events = vec![
        call("t1", "plain"),
        call("t2", "plain2"),
        reply("REPORT"),
        call("b1", "plain"),
        reply("bystander"),
    ];
    let w = world_of(events, judging_echo()).await;
    tool(&w, "plain2").await;
    echo_own_runs(&w).await;
    echo_run(&w, "general").await;
    run_pending(&w).await;
    assert_eq!(
        answer(&w, "t1"),
        tool_call_refused_by("echo", None),
        "the deny refused the inner call"
    );
    assert_eq!(
        answer(&w, "t2"),
        "REPLACED",
        "the replace replaced the inner result"
    );
    assert!(
        w.jobs.received_for("plain").is_empty(),
        "the refused call never ran"
    );

    turn(&w).await;
    assert_eq!(answer(&w, "b1"), "ok", "the bystander's call is not judged");
    let kinds: Vec<Value> = seen(&w.cap, ECHO)
        .iter()
        .map(|s| s.args["turn_kind"].clone())
        .collect();
    assert_eq!(
        kinds,
        vec![json!("agent_run"); 3],
        "echo saw its run's two calls and one result, nothing of the turn"
    );
}

// ------------------------------------------------------------------------------------------------ an unreadable stored scope

const GX: &str = "https://gx.caps.svc.cluster.local:8443/mcp";
const POST_HOOK: &str = "kubeclaw.on_turn_post";
const UNREADABLE: &str = "guard hook scope cannot be read; the guard fails closed";

/// `gx` declares `hooks` with the stored `hook_config` (written directly: no PUT admits these values).
async fn seed_gx(w: &W, hooks: &[&str], config: Value) {
    sqlx::query("UPDATE capability_manifest SET hooks = $1, hook_config = $2 WHERE name = 'gx'")
        .bind(hooks.iter().map(|h| h.to_string()).collect::<Vec<_>>())
        .bind(config)
        .execute(&w.pool)
        .await
        .unwrap();
}

/// The hook requests `gx` received, by hook name.
fn gx_calls(w: &W, hook: &str) -> usize {
    w.cap
        .calls()
        .iter()
        .filter(|(e, _, t)| e == GX && t == hook)
        .count()
}

/// Waits (bounded, polling) until `gx` received `n` `on_turn_post` requests: the non-guard hook of the same row still works.
async fn wait_turn_post(w: &W, n: usize) {
    tokio::time::timeout(WAIT, async {
        while gx_calls(w, POST_HOOK) < n {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "on_turn_post was called {} times, not {n}",
            gx_calls(w, POST_HOOK)
        )
    });
}

/// The captured log lines naming `gx` that carry the unreadable-scope error.
fn unreadable_lines() -> Vec<String> {
    let buf = common::shared_log_buf();
    let text = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    text.lines()
        .filter(|l| l.contains(UNREADABLE) && l.contains("capability=gx"))
        .map(String::from)
        .collect()
}

/// A stored scope the reader cannot read on a guard of `gx` (`on_error: open`; an unknown string, an entry that is not an object, a
/// whole `hook_config` that is not an object, `own_runs` on a turn or reply guard) fails closed for every call of its phase: an ordinary
/// turn's tool call is refused with the fixed unavailable text, a tool result is withheld with it, a reply is withheld and a turn
/// refused; `gx` is never dialled for the guard, its non-guard `on_turn_post` on the same row still runs, and one `error` line names the
/// capability and the hook but never the stored value. Replacing the row needs `admin:roles` (the old scope may have been `all`); after
/// a re-PUT with `granted` the same turn passes.
#[tokio::test]
async fn a_seeded_unknown_scope_fails_closed_in_both_tool_phases() {
    let _logs = common::shared_log_buf();
    let events = vec![
        call("a1", "plain"),
        reply("A"),
        call("c1", "plain"),
        reply("C"),
        call("d1", "plain"),
        reply("D"),
        call("b1", "plain"),
        reply("B"),
        reply("hello"),
        call("g1", "plain"),
        reply("G"),
    ];
    let w = world_of(events, fake(&[GX])).await;
    common::seed_capability(&w.pool, "gx", GX, &[]).await;
    grant_both(&w.pool, &w.alice, "chan-1", "capability:gx").await;
    let open_bogus = json!({"scope": "bogus", "on_error": "open"});
    // `own_runs` is no turn scope: stored on a turn or reply guard it cannot be read either
    let own_runs_open = json!({"scope": "own_runs", "on_error": "open"});
    let mut posts = 0;

    // the call phase: an unknown string, an entry that is not an object, a hook_config that is not an object
    for (id, config) in [
        ("a1", json!({CALL_HOOK: open_bogus.clone()})),
        ("c1", json!({CALL_HOOK: "all"})),
        ("d1", json!("bogus")),
    ] {
        seed_gx(&w, &[CALL_HOOK, POST_HOOK], config.clone()).await;
        turn(&w).await;
        assert_eq!(
            answer(&w, id),
            tool_call_refused_unavailable("gx"),
            "{config}: the call is refused closed"
        );
        assert!(
            w.jobs.received_for("plain").is_empty(),
            "{config}: and never ran"
        );
        assert_eq!(gx_calls(&w, CALL_HOOK), 0, "{config}: gx is never dialled");
        posts += 1;
        wait_turn_post(&w, posts).await;
    }
    // one line per phase evaluation, at error level, naming the capability and the hook
    let lines = unreadable_lines();
    assert!(
        lines.len() == 3
            && lines
                .iter()
                .all(|l| l.contains(" ERROR ") && l.contains(r#"hook="kubeclaw.on_tool_call""#)),
        "{lines:?}"
    );

    // the result phase
    seed_gx(
        &w,
        &[RESULT_HOOK, POST_HOOK],
        json!({RESULT_HOOK: open_bogus.clone()}),
    )
    .await;
    turn(&w).await;
    assert_eq!(
        answer(&w, "b1"),
        withheld_unavailable("gx"),
        "the result is withheld closed"
    );
    assert_eq!(w.jobs.received_for("plain").len(), 1, "the call itself ran");
    assert_eq!(gx_calls(&w, RESULT_HOOK), 0, "gx is never dialled");
    posts += 1;
    wait_turn_post(&w, posts).await;
    assert!(
        unreadable_lines()[3..]
            .iter()
            .map(|l| l.contains(r#"hook="kubeclaw.on_tool_result""#))
            .eq([true]),
        "{:?}",
        unreadable_lines()
    );

    // the reply plan keeps the row, then the reply phase fails it (a stored `own_runs` on the reply guard)
    seed_gx(
        &w,
        &["kubeclaw.on_turn_reply", POST_HOOK],
        json!({"kubeclaw.on_turn_reply": own_runs_open.clone()}),
    )
    .await;
    turn(&w).await;
    assert_eq!(
        w.sink.last_end().text,
        kubeclaw_coordinator::turn::hooks::reply_withheld_unavailable("gx"),
        "the reply is withheld"
    );
    assert_eq!(
        gx_calls(&w, "kubeclaw.on_turn_reply"),
        0,
        "gx is never dialled"
    );
    posts += 1;
    wait_turn_post(&w, posts).await;
    assert!(
        unreadable_lines()[4..]
            .iter()
            .map(|l| l.contains(r#"hook="kubeclaw.on_turn_reply""#))
            .eq([true]),
        "{:?}",
        unreadable_lines()
    );

    // the turn phase: refused before the model is asked (a stored `own_runs` on the turn guard)
    seed_gx(
        &w,
        &["kubeclaw.on_turn_pre", POST_HOOK],
        json!({"kubeclaw.on_turn_pre": own_runs_open.clone()}),
    )
    .await;
    let asked = w.llm.requests().len();
    turn(&w).await;
    assert_eq!(
        w.llm.requests().len(),
        asked,
        "the turn is refused before any model request"
    );
    assert!(w.sink.last_end().error.is_some(), "{:?}", w.sink.last_end());
    assert_eq!(
        gx_calls(&w, "kubeclaw.on_turn_pre"),
        0,
        "gx is never dialled"
    );
    assert!(
        unreadable_lines()[5..]
            .iter()
            .map(|l| l.contains(r#"hook="kubeclaw.on_turn_pre""#))
            .eq([true]),
        "{:?}",
        unreadable_lines()
    );

    let buf = common::shared_log_buf();
    let logged = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    assert!(
        !logged
            .lines()
            .any(|l| l.contains("capability=gx") && l.contains("bogus")),
        "the stored value is never logged"
    );

    // Replacing the unreadable row needs admin:roles; with it, a re-PUT with `granted` makes the same turn pass.
    seed_gx(
        &w,
        &[CALL_HOOK, POST_HOOK],
        json!({CALL_HOOK: open_bogus.clone()}),
    )
    .await;
    let addr =
        common::spawn_admin_server_with_turns(w.pool.clone(), w.deps.turn_control.clone()).await;
    common::approvals_world::seed_password(&w.pool, w.alice).await;
    grant_role(
        &w.pool,
        "user",
        &w.alice.0.to_string(),
        "admin",
        "admin:capabilities",
    )
    .await;
    let token = common::http_login(addr, "alice", common::approvals_world::PASSWORD).await;
    let mut manifest = common::admin_http::manifest("gx", None);
    manifest["endpoint"] = json!(GX);
    manifest["hooks"] = json!([CALL_HOOK, POST_HOOK]);
    manifest["hook_config"] = json!({CALL_HOOK: {"scope": "granted", "on_error": "open"}});
    let put = || {
        reqwest::Client::new()
            .put(format!("http://{addr}/admin/registry/capabilities/gx"))
            .bearer_auth(&token)
            .json(&manifest)
            .send()
    };
    let r = put().await.unwrap();
    assert_eq!(
        r.status().as_u16(),
        403,
        "an unreadable scope may have been all"
    );
    assert_eq!(
        r.json::<Value>().await.unwrap()["code"],
        "escalation_refused"
    );
    grant_role(
        &w.pool,
        "user",
        &w.alice.0.to_string(),
        "admin",
        "admin:roles",
    )
    .await;
    let r = put().await.unwrap();
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    turn(&w).await;
    assert_eq!(
        answer(&w, "g1"),
        "ok",
        "after the re-PUT the same turn passes"
    );
    assert_eq!(gx_calls(&w, CALL_HOOK), 1, "and gx is asked");
}

// ------------------------------------------------------------------------------------------------ regression

/// `granted` and `all` keep their meaning beside `own_runs`: in an ordinary turn the `granted` guard `gg` is called with the grant and
/// the `granted` guard `guard` is not without it, the `all` guard `ga` is called without any grant (and never authorized), and the
/// `own_runs` guard `echo` is not called.
#[tokio::test]
async fn a_granted_and_an_all_guard_keep_their_behaviour() {
    let w = world_of(
        vec![call("t1", "plain"), reply("done")],
        fake(&[ECHO, GG, GUARD, GA]),
    )
    .await;
    echo_own_runs(&w).await;
    seed_guard(&w, "gg", GG, "granted", true).await;
    seed_guard(&w, "guard", GUARD, "granted", false).await;
    seed_guard(&w, "ga", GA, "all", false).await;
    // as ungranted as `ga`, and no hook: authorized exactly where every capability is (the turn lists its tools)
    common::seed_capability(&w.pool, "twin", "http://twin.test/mcp", &[]).await;
    turn(&w).await;
    assert_eq!(answer(&w, "t1"), "ok");
    assert_eq!(
        seen_for(&w.cap, GG, "plain"),
        (1, 1),
        "granted, with the grant: called"
    );
    assert_eq!(
        seen_for(&w.cap, GUARD, "plain"),
        (0, 0),
        "granted, without the grant: not called"
    );
    assert_eq!(
        seen_for(&w.cap, GA, "plain"),
        (1, 1),
        "all: called without the grant"
    );
    assert_eq!(
        authz(&w.pool, "capability:ga").await.len(),
        authz(&w.pool, "capability:twin").await.len(),
        "an all row asks no authorization"
    );
    assert_eq!(
        authz(&w.pool, "capability:guard").await.len(),
        authz(&w.pool, "capability:twin").await.len() + 1,
        "a granted row asks once"
    );
    assert!(
        seen(&w.cap, ECHO).is_empty(),
        "own_runs: not called in an ordinary turn"
    );
}
