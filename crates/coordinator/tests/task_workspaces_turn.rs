//! Task-scoped sandboxes and volumes in the turn loop (docs/specs/2026-12-23-v2-task-workspaces.md TW4, TW12, TW22, TW26): the listing,
//! the refusals outside a background run, and per-call task volumes. Real Postgres, the Fake runner's PVCs.
//!
//! The metric counters are process-global: every test names its classes and sandboxes uniquely.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{done, grant_both, insert_channel, insert_user, result_text, rich_deps, turn_ctx};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::fake_sync::Gate;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobRunner, ToolInvocation};
use kubeclaw_coordinator::jobs::{VolumeMount, WarmExecError, WarmPhase, WarmPodSpec, WorkSource};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::volume_sweep;
use kubeclaw_coordinator::task::warm_sweep::sweep_once;
use kubeclaw_coordinator::turn::control::{ManagedVolumes, SandboxWarm, TurnControl};
use kubeclaw_coordinator::turn::sandbox::{self, SandboxOffer, SANDBOX_EXEC_TOOL};
use kubeclaw_coordinator::turn::tools::visible_registry_tools_among;
use kubeclaw_coordinator::turn::{volume, OutboundRich, TurnContext, TurnKind};
use kubeclaw_coordinator::{run_turn, FakeCapability, OutboundSink, RouteOutcome, TurnDeps};
use kubeclaw_store::sandbox::SandboxManifest;
use kubeclaw_store::volume::{self as vol, Caps, VolumeClass, VolumeDecl, VolumeRow};
use kubeclaw_store::warm_sandbox as store;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const CHAN: &str = "chan-1";
const HANG: Duration = Duration::from_secs(30);
const IMAGE: &str =
    "registry.example/box@sha256:0000000000000000000000000000000000000000000000000000000000000000";

// ---------- harness ----------

struct Sink;

#[async_trait]
impl OutboundSink for Sink {
    fn bind_turn(&self, _t: &str, _i: &str) {}
    async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(
        &self,
        _t: &str,
        _text: &str,
        _e: Option<String>,
        _r: OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        Ok(RouteOutcome::Delivered)
    }
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    jobs: Arc<FakeJobRunner>,
    deps: Arc<TurnDeps>,
    llm: Arc<FakeLlm>,
}

fn warm_settings() -> SandboxWarm {
    SandboxWarm {
        enabled: true,
        max_seconds: 3600,
        per_principal: 5,
        total: 50,
        task_max_seconds: 86400,
        task_per_principal: 4,
    }
}

async fn world() -> W {
    world_with(vec![], warm_settings()).await
}

async fn world_with(script: Vec<Vec<StreamEvent>>, warm: SandboxWarm) -> W {
    world_leased(script, warm, None).await
}

/// [`world_with`] whose background runs (and so every per-call volume lease) last `lease` instead of the default.
async fn world_leased(
    script: Vec<Vec<StreamEvent>>,
    warm: SandboxWarm,
    lease: Option<Duration>,
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    let jobs = Arc::new(FakeJobRunner::new(HashMap::new()));
    let llm = Arc::new(FakeLlm::scripted(script));
    let cap = FakeCapability::new(vec![], HashMap::<String, CallResult>::new());
    let mut d = rich_deps(pool.clone(), llm.clone(), Arc::new(cap), Arc::new(Sink));
    d.jobs = jobs.clone();
    if let Some(agent_run_lease) = lease {
        d.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
            agent_run_lease,
            ..Default::default()
        }));
    }
    d.turn_control = Arc::new(
        TurnControl::default()
            .with_sandbox_exec(true)
            .with_sandbox_warm(warm)
            .with_warm_start_wait(Duration::from_secs(2))
            .with_volumes(ManagedVolumes {
                enabled: true,
                caps: Caps {
                    per_principal: 10,
                    principal_mib: 1_000_000,
                    total: 100,
                },
            }),
    );
    W {
        pool,
        _g: g,
        alice,
        jobs,
        deps: Arc::new(d),
        llm,
    }
}

fn task_class(name: &str) -> VolumeClass {
    VolumeClass {
        name: name.into(),
        scope: "task".into(),
        size_mib: Some(128),
        storage_class: None,
        idle_days: None,
        claim: None,
        description: String::new(),
        retain_seconds: 0,
    }
}

async fn put_task_class(w: &W, name: &str) {
    vol::put_class(&w.pool, &task_class(name)).await.unwrap();
}

fn decl(class: &str, path: &str) -> VolumeDecl {
    VolumeDecl {
        class: class.into(),
        path: path.into(),
        read_only: None,
    }
}

/// A sandbox granted to alice (and the channel); `warm` is the stored `warm` block.
async fn add_sandbox(w: &W, name: &str, warm: Option<Value>, volumes: Vec<VolumeDecl>) {
    add_sandbox_with(w, name, warm, volumes, true, true).await;
}

/// [`add_sandbox`] granting the sandbox and/or its volume classes only when asked.
async fn add_sandbox_with(
    w: &W,
    name: &str,
    warm: Option<Value>,
    volumes: Vec<VolumeDecl>,
    grant_sandbox: bool,
    grant_volumes: bool,
) {
    kubeclaw_store::sandbox::put(
        &w.pool,
        &SandboxManifest {
            name: name.into(),
            image: IMAGE.into(),
            description: format!("the {name} sandbox"),
            commands: json!({"mode": "allowlist", "allow": ["/bin/echo"]}),
            network: "none".into(),
            credentials: vec![],
            runtime_class: None,
            limits: json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256}),
            approval: "never".into(),
            warm,
            run_as: None,
            volumes: volumes.clone(),
            export: true,
        },
    )
    .await
    .unwrap();
    if grant_sandbox {
        grant_both(&w.pool, &w.alice, CHAN, &format!("sandbox:{name}")).await;
    }
    for d in volumes.iter().filter(|_| grant_volumes) {
        grant_both(&w.pool, &w.alice, CHAN, &format!("volume:{}", d.class)).await;
    }
}

fn task_warm() -> Option<Value> {
    Some(json!({"idle_seconds": 900, "max_seconds": 3600, "scope": "task"}))
}

/// A registry tool declaring `volumes`, granted to alice and the channel together with every declared class.
async fn add_tool(w: &W, name: &str, volumes: &[VolumeDecl]) {
    add_tool_with(w, name, volumes, true).await;
}

async fn add_tool_with(w: &W, name: &str, volumes: &[VolumeDecl], grant_volumes: bool) {
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, volumes) \
         VALUES ($1, $2, 'a tool', '{}'::jsonb, '{}', '{}'::jsonb, 30, false, $3)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(serde_json::to_value(volumes).unwrap())
    .execute(&w.pool)
    .await
    .unwrap();
    grant_both(&w.pool, &w.alice, CHAN, &format!("tool:{name}")).await;
    for d in volumes.iter().filter(|_| grant_volumes) {
        grant_both(&w.pool, &w.alice, CHAN, &format!("volume:{}", d.class)).await;
    }
}

/// A running task of alice on conversation `c1`; the conversation's id is returned with it.
async fn running_task(w: &W) -> Uuid {
    running_task_of(w, w.alice, "c1").await
}

/// A running task of `principal` on the conversation `reference`.
async fn running_task_of(w: &W, principal: PrincipalId, reference: &str) -> Uuid {
    let conv = turn_ctx(&w.pool, principal, CHAN, reference)
        .await
        .conversation
        .0;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
         conversation_id, origin_turn_id, description, deadline_at) \
         VALUES ($1, 'capability', 'echo', $2, $2, $3, $4, $6, $5, 't0', 'a task', now() + interval '2 hours')",
    )
    .bind(id)
    .bind(format!("ext-{id}"))
    .bind(principal.0)
    .bind(CHAN)
    .bind(conv)
    .bind(reference)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

async fn end_task(w: &W, id: Uuid) {
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'user' WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
}

/// A live (inbound) context, or a background run's context scoped to `scope_task`.
async fn ctx_of(w: &W, scope_task: Option<Uuid>) -> TurnContext {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    ctx.native_identity = Some("alice-native".into());
    if scope_task.is_some() {
        ctx.kind = TurnKind::AgentRun {
            run: Uuid::new_v4(),
            user_present: true,
            depth: 0,
            nest: false,
            scope_task,
            budget_root: None,
        };
    } else {
        ctx.kind = TurnKind::Inbound;
    }
    ctx
}

async fn listing(
    w: &W,
    ctx: &TurnContext,
    warm: bool,
    reachable: bool,
) -> Option<(String, Vec<String>)> {
    let offer = sandbox::offer(
        &w.pool,
        w.deps.policy.as_ref(),
        ctx,
        SandboxOffer {
            enabled: true,
            warm,
            exports: false,
            approval_reachable: reachable,
            jobs: w.jobs.as_ref(),
            volumes: volume::available(&w.deps),
            scope_task: None,
        },
    )
    .await
    .unwrap()?;
    assert_eq!(offer.name, SANDBOX_EXEC_TOOL);
    let names = offer.input_schema["properties"]["sandbox"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    Some((offer.description, names))
}

async fn registry_names(w: &W, ctx: &TurnContext) -> Vec<String> {
    visible_registry_tools_among(
        &w.pool,
        w.deps.policy.as_ref(),
        ctx,
        volume::available(&w.deps),
        &mut HashMap::new(),
        &|_| true,
    )
    .await
    .unwrap()
    .into_iter()
    .map(|t| t.name)
    .collect()
}

fn invocation() -> ToolInvocation {
    ToolInvocation {
        tool: "t".into(),
        arguments: Value::Null,
        turn_id: "t".into(),
        workspace: "/w".into(),
        exec_spec: None,
        mounts: vec![],
        job_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
        egress_admitted: None,
    }
}

async fn prepare(
    w: &W,
    ctx: &TurnContext,
    decls: &[VolumeDecl],
) -> Result<Option<volume::Held>, volume::Refusal> {
    volume::prepare(
        &w.deps,
        ctx,
        decls,
        "t",
        &mut invocation(),
        Duration::from_secs(5),
    )
    .await
}

async fn rows(w: &W, class: &str) -> Vec<VolumeRow> {
    vol::instances(&w.pool, class).await.unwrap()
}

async fn wait_state(w: &W, id: Uuid, state: &str) {
    tokio::time::timeout(HANG, async {
        loop {
            if vol::get_instance(&w.pool, id)
                .await
                .unwrap()
                .is_some_and(|r| r.state == state)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{id} never became {state}"));
}

// ---------- the listing ----------

#[tokio::test]
async fn a_task_sandbox_is_absent_from_a_live_turns_listing_and_a_forced_call_is_refused() {
    let w = world().await;
    add_sandbox(&w, "box-task", task_warm(), vec![]).await;
    add_sandbox(&w, "box-plain", None, vec![]).await;
    let task = running_task(&w).await;

    let live = ctx_of(&w, None).await;
    let (desc, names) = listing(&w, &live, true, true)
        .await
        .expect("the plain sandbox is offered");
    assert_eq!(names, ["box-plain"]);
    assert!(!desc.contains("box-task"), "{desc}");

    let run = ctx_of(&w, Some(task)).await;
    let (desc, names) = listing(&w, &run, true, true).await.unwrap();
    assert_eq!(names, ["box-plain", "box-task"]);
    assert!(desc.contains("box-task"), "{desc}");

    // The call-time guard: a task sandbox outside a background run is the exact refusal, before anything starts.
    assert_eq!(
        sandbox::task_refusal(&live),
        Some("available only in background runs")
    );
    assert_eq!(sandbox::task_refusal(&run), None);
    assert_eq!(w.jobs.warm_starts(), 0);
}

#[tokio::test]
async fn a_run_that_cannot_reach_an_approval_does_not_see_the_task_sandbox() {
    let w = world().await;
    add_sandbox(&w, "box-task2", task_warm(), vec![]).await;
    let task = running_task(&w).await;
    let run = ctx_of(&w, Some(task)).await;
    assert!(
        listing(&w, &run, true, true).await.is_some(),
        "twin: reachable, the sandbox is listed"
    );
    assert!(
        listing(&w, &run, true, false).await.is_none(),
        "TW26: no new authority without an approval"
    );
}

#[tokio::test]
async fn a_tool_with_a_task_volume_is_absent_from_a_live_turn_and_a_forced_call_is_refused() {
    let w = world().await;
    put_task_class(&w, "wk_tool").await;
    let decls = [decl("wk_tool", "/data")];
    add_tool(&w, "vt_task", &decls).await;
    let task = running_task(&w).await;
    let live = ctx_of(&w, None).await;
    let run = ctx_of(&w, Some(task)).await;
    assert!(!registry_names(&w, &live)
        .await
        .contains(&"vt_task".to_string()));
    assert!(registry_names(&w, &run)
        .await
        .contains(&"vt_task".to_string()));

    let refusal = volume::check_call(&w.deps, &live, &decls, None)
        .await
        .unwrap()
        .expect("refused");
    assert_eq!(refusal.text, "available only in background runs");
    assert_eq!(
        refusal.code,
        kubeclaw_coordinator::turn::failure::FailureCode::ToolUnavailable
    );
    assert!(volume::check_call(&w.deps, &run, &decls, None)
        .await
        .unwrap()
        .is_none());
    assert!(rows(&w, "wk_tool").await.is_empty());
}

#[tokio::test]
async fn with_the_warm_switch_off_a_task_sandbox_is_a_per_call_sandbox() {
    let w = world().await;
    put_task_class(&w, "wk_off").await;
    add_sandbox(&w, "box-off-plain", task_warm(), vec![]).await;
    add_sandbox(
        &w,
        "box-off-vol",
        task_warm(),
        vec![decl("wk_off", "/work")],
    )
    .await;
    let live = ctx_of(&w, None).await;
    let (_, names) = listing(&w, &live, false, true).await.expect("listed");
    assert_eq!(
        names,
        ["box-off-plain"],
        "per-call with no task class: listed; with one: still background only"
    );
    assert!(
        listing(&w, &live, true, true).await.is_none(),
        "twin: warm on, both are task sandboxes"
    );
    let task = running_task(&w).await;
    let run = ctx_of(&w, Some(task)).await;
    let (_, names) = listing(&w, &run, false, true).await.unwrap();
    assert_eq!(names, ["box-off-plain", "box-off-vol"]);
}

// ---------- per-call task volumes ----------

#[tokio::test]
async fn a_run_with_a_scope_task_but_a_nil_conversation_is_refused_it_needs_a_conversation() {
    let w = world().await;
    put_task_class(&w, "wk").await;
    let task = running_task(&w).await;
    let mut ctx = ctx_of(&w, Some(task)).await;
    ctx.conversation = kubeclaw_coordinator::ids::ConversationId(Uuid::nil());
    assert_eq!(
        sandbox::task_refusal(&ctx),
        Some("this sandbox needs a conversation")
    );
    let err = prepare(&w, &ctx, &[decl("wk", "/data")])
        .await
        .err()
        .expect("refused");
    assert_eq!(err.text, "the volume 'wk' needs a conversation");
    assert!(rows(&w, "wk").await.is_empty());
}

#[tokio::test]
async fn a_per_call_sandbox_with_a_task_volume_shares_it_between_sibling_runs_and_not_between_tasks(
) {
    let w = world().await;
    put_task_class(&w, "wk_share").await;
    let decls = [decl("wk_share", "/data")];
    let (t1, t2) = (running_task(&w).await, running_task(&w).await);

    // Outside a background run: the exact refusal, and nothing was created.
    let live = ctx_of(&w, None).await;
    let err = prepare(&w, &live, &decls).await.err().expect("refused");
    assert_eq!(err.text, "available only in background runs");
    assert!(rows(&w, "wk_share").await.is_empty());

    let (a, b) = (ctx_of(&w, Some(t1)).await, ctx_of(&w, Some(t1)).await);
    let held = prepare(&w, &a, &decls)
        .await
        .map_err(|e| e.text)
        .unwrap()
        .unwrap();
    drop(held);
    let first = rows(&w, "wk_share").await;
    assert_eq!(first.len(), 1);
    assert_eq!(
        (first[0].task_id, first[0].scope.as_str()),
        (Some(t1), "task")
    );
    wait_state(&w, first[0].id, "ready").await;
    let held = prepare(&w, &b, &decls)
        .await
        .map_err(|e| e.text)
        .unwrap()
        .unwrap();
    drop(held);
    assert_eq!(
        rows(&w, "wk_share").await.len(),
        1,
        "the sibling run reuses the row"
    );
    wait_state(&w, first[0].id, "ready").await;

    let other = ctx_of(&w, Some(t2)).await;
    drop(
        prepare(&w, &other, &decls)
            .await
            .map_err(|e| e.text)
            .unwrap()
            .unwrap(),
    );
    let all = rows(&w, "wk_share").await;
    assert_eq!(all.len(), 2);
    assert_ne!(all[0].pvc_name, all[1].pvc_name);
    assert_eq!(w.jobs.pvc_names().len(), 2, "one PVC per task");

    end_task(&w, t1).await;
    let err = prepare(&w, &a, &decls).await.err().expect("refused");
    assert_eq!(err.text, "the task has ended");
}

#[tokio::test]
async fn hidden_task_sandboxes_do_not_use_up_the_authorization_budget() {
    let w = world().await;
    // More than the 64-check budget of hidden task sandboxes sort before the visible ones.
    for i in 0..70 {
        add_sandbox(&w, &format!("a-task-{i:02}"), task_warm(), vec![]).await;
    }
    for name in ["z-plain-1", "z-plain-2"] {
        add_sandbox(&w, name, None, vec![]).await;
    }
    let live = ctx_of(&w, None).await;
    let (_, names) = listing(&w, &live, true, true)
        .await
        .expect("the plain sandboxes are offered");
    assert_eq!(names, ["z-plain-1", "z-plain-2"]);
}

// ---------- task-scoped warm pods ----------

fn call(id: &str, args: Value) -> StreamEvent {
    StreamEvent::ToolCall {
        id: id.into(),
        name: SANDBOX_EXEC_TOOL.into(),
        arguments: args,
    }
}

/// One model turn per `(call id, sandbox)`: it calls the sandbox, then answers.
fn script(calls: &[(&str, &str)]) -> Vec<Vec<StreamEvent>> {
    calls
        .iter()
        .flat_map(|(id, sandbox)| {
            [
                vec![
                    call(id, json!({"sandbox": sandbox, "argv": ["/bin/echo", "x"]})),
                    StreamEvent::End {
                        stop_reason: "tool_use".into(),
                    },
                ],
                done(),
            ]
        })
        .collect()
}

async fn run_in(w: &W, ctx: TurnContext) {
    run_turn(&w.deps, ctx, Some("go".into()), Vec::new())
        .await
        .expect("run_turn");
}

/// The text of the result of call `id`, from the newest request that holds it.
fn seen(w: &W, id: &str) -> String {
    let req = w
        .llm
        .requests()
        .into_iter()
        .rev()
        .find(|r| {
            r.messages
                .iter()
                .flat_map(|m| m.content.as_array().into_iter().flatten())
                .any(|b| b["tool_use_id"] == id)
        })
        .unwrap_or_else(|| panic!("no request carries a result for {id}"));
    result_text(&req, id)
}

/// `(task_id, state, generation, stop_reason, pod_name)` of a warm row.
type WarmRowFacts = (Option<Uuid>, String, i32, Option<String>, String);

async fn warm_rows(w: &W, sandbox: &str) -> Vec<WarmRowFacts> {
    sqlx::query_as("SELECT task_id, state, generation, stop_reason, pod_name FROM warm_sandbox WHERE sandbox = $1 ORDER BY created_at, id")
        .bind(sandbox)
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

/// A live context in conversation `reference` of the channel (`ctx_of` uses `c1`).
async fn live_in(w: &W, reference: &str) -> TurnContext {
    let mut ctx = ctx_of(w, None).await;
    let other = turn_ctx(&w.pool, w.alice, CHAN, reference).await;
    ctx.conversation = other.conversation;
    ctx.conversation_ref = other.conversation_ref;
    ctx
}

fn conversation_warm() -> Option<Value> {
    Some(json!({"idle_seconds": 900, "max_seconds": 3600}))
}

#[tokio::test]
async fn sibling_runs_of_one_task_share_a_pod_and_a_second_task_gets_its_own() {
    let w = world_with(
        script(&[("c1", "tp-sib"), ("c2", "tp-sib"), ("c3", "tp-sib")]),
        warm_settings(),
    )
    .await;
    add_sandbox(&w, "tp-sib", task_warm(), vec![]).await;
    let (t1, t2) = (running_task(&w).await, running_task(&w).await);
    for (i, t) in [t1, t1, t2].into_iter().enumerate() {
        run_in(&w, ctx_of(&w, Some(t)).await).await;
        assert_eq!(seen(&w, &format!("c{}", i + 1)), "/bin/echo x");
    }
    let rows = warm_rows(&w, "tp-sib").await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!((rows[0].0, rows[1].0), (Some(t1), Some(t2)));
    assert_eq!(w.jobs.warm_starts(), 2);
    let pods: Vec<String> = w.jobs.warm_exec_log().into_iter().map(|e| e.0).collect();
    assert_eq!(pods.len(), 3);
    assert_eq!(pods[0], pods[1], "the two sibling runs share a pod");
    assert_ne!(pods[1], pods[2], "the other task has its own");
    assert_ne!(
        w.jobs.warm_pod_spec(&pods[0]).unwrap().warm_id,
        w.jobs.warm_pod_spec(&pods[2]).unwrap().warm_id
    );
}

#[tokio::test]
async fn changing_the_scope_restarts_the_pod_through_the_fingerprint() {
    let w = world_with(
        script(&[("c1", "tp-fp"), ("c2", "tp-fp"), ("c3", "tp-fp")]),
        warm_settings(),
    )
    .await;
    add_sandbox(&w, "tp-fp", task_warm(), vec![]).await;
    let t1 = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(t1)).await).await;
    // Same scope, another idle time: the fingerprint differs, so the task's pod is replaced.
    let changed = Some(json!({"idle_seconds": 600, "max_seconds": 3600, "scope": "task"}));
    add_sandbox(&w, "tp-fp", changed, vec![]).await;
    run_in(&w, ctx_of(&w, Some(t1)).await).await;
    assert!(
        seen(&w, "c2").starts_with("(a new sandbox was started"),
        "{}",
        seen(&w, "c2")
    );
    let live = warm_rows(&w, "tp-fp").await;
    assert_eq!(live.len(), 1, "{live:?}");
    assert_eq!((live[0].0, live[0].2), (Some(t1), 2));
    // Another scope: a conversation row under its own key; the task's row is left alone.
    add_sandbox(&w, "tp-fp", conversation_warm(), vec![]).await;
    run_in(&w, ctx_of(&w, None).await).await;
    let rows = warm_rows(&w, "tp-fp").await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows.iter().filter(|r| r.0 == Some(t1)).count(), 1);
    assert_eq!(rows.iter().filter(|r| r.0.is_none()).count(), 1);
}

#[tokio::test]
async fn a_task_pod_survives_the_conversation_ceiling_while_its_task_runs_and_a_conversation_pod_does_not(
) {
    let mut settings = warm_settings();
    settings.max_seconds = 14_400;
    let w = world_with(
        script(&[("c1", "tp-ceil-task"), ("c2", "tp-ceil-conv")]),
        settings,
    )
    .await;
    add_sandbox(&w, "tp-ceil-task", task_warm(), vec![]).await;
    add_sandbox(&w, "tp-ceil-conv", conversation_warm(), vec![]).await;
    let task = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    run_in(&w, ctx_of(&w, None).await).await;
    sqlx::query("UPDATE warm_sandbox SET created_at = now() - interval '5 hours', expires_at = now() + interval '19 hours' WHERE sandbox LIKE 'tp-ceil-%'")
        .execute(&w.pool)
        .await
        .unwrap();
    w.jobs.set_warm_delete_leaves_pod(true);
    sweep_once(&w.deps).await.unwrap();
    let t = warm_rows(&w, "tp-ceil-task").await;
    assert_eq!(
        (t[0].1.as_str(), t[0].3.as_deref()),
        ("ready", None),
        "{t:?}"
    );
    let c = warm_rows(&w, "tp-ceil-conv").await;
    assert_eq!(
        (c[0].1.as_str(), c[0].3.as_deref()),
        ("stopping", Some("expired")),
        "{c:?}"
    );
}

#[tokio::test]
async fn a_task_pods_lifetime_is_the_smaller_of_the_manifest_and_the_task_ceiling() {
    let mut settings = warm_settings();
    settings.task_max_seconds = 7200;
    let w = world_with(script(&[("c1", "tp-life")]), settings).await;
    let manifest = Some(json!({"idle_seconds": 900, "max_seconds": 86400, "scope": "task"}));
    add_sandbox(&w, "tp-life", manifest, vec![]).await;
    let task = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let secs: f64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM expires_at - created_at)::float8 FROM warm_sandbox WHERE sandbox = 'tp-life'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!((secs - 7200.0).abs() < 1.0, "{secs}");
    let pod = warm_rows(&w, "tp-life").await[0].4.clone();
    assert_eq!(
        w.jobs.warm_pod_spec(&pod).unwrap().lifetime,
        Duration::from_secs(7200)
    );
}

#[tokio::test]
async fn the_task_cap_counts_task_rows_only() {
    let mut settings = warm_settings();
    settings.per_principal = 2;
    let calls = [
        ("c1", "tp-cap-conv"),
        ("c2", "tp-cap-conv"),
        ("c3", "tp-cap-task"),
        ("c4", "tp-cap-task"),
        ("c5", "tp-cap-task"),
        ("c6", "tp-cap-task"),
        ("c7", "tp-cap-task"),
        ("c8", "tp-cap-conv"),
    ];
    let w = world_with(script(&calls), settings).await;
    add_sandbox(&w, "tp-cap-task", task_warm(), vec![]).await;
    add_sandbox(&w, "tp-cap-conv", conversation_warm(), vec![]).await;
    let too_many = "too many warm sandboxes are running; try again later";
    // Two conversation pods fill the conversation cap (2); four task pods still start (task cap 4).
    for (id, conv) in [("c1", "k1"), ("c2", "k2")] {
        run_in(&w, live_in(&w, conv).await).await;
        assert_eq!(seen(&w, id), "/bin/echo x");
    }
    for id in ["c3", "c4", "c5", "c6"] {
        let t = running_task(&w).await;
        run_in(&w, ctx_of(&w, Some(t)).await).await;
        assert_eq!(seen(&w, id), "/bin/echo x", "task pod {id}");
    }
    let t = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(t)).await).await;
    assert_eq!(seen(&w, "c7"), too_many, "the fifth task pod");
    run_in(&w, live_in(&w, "k3").await).await;
    assert_eq!(seen(&w, "c8"), too_many, "the third conversation pod");
}

#[tokio::test]
async fn a_start_after_the_task_ended_is_refused_and_leaves_no_row_and_no_pvc() {
    let w = world_with(
        script(&[("c1", "tp-end"), ("c2", "tp-end")]),
        warm_settings(),
    )
    .await;
    add_sandbox(&w, "tp-end", task_warm(), vec![]).await;
    let task = running_task(&w).await;
    end_task(&w, task).await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c1"), "the task has ended");
    assert!(warm_rows(&w, "tp-end").await.is_empty());
    assert_eq!(w.jobs.warm_starts(), 0);

    // A call racing the end: the task's row is locked by the ending transaction while the call starts.
    let racing = running_task(&w).await;
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'user' WHERE id = $1")
        .bind(racing)
        .execute(&mut *tx)
        .await
        .unwrap();
    let ctx = ctx_of(&w, Some(racing)).await;
    let deps = w.deps.clone();
    let call =
        tokio::spawn(async move { run_turn(&deps, ctx, Some("go".into()), Vec::new()).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !call.is_finished(),
        "the start waits for the ending transaction"
    );
    tx.commit().await.unwrap();
    tokio::time::timeout(HANG, call)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(seen(&w, "c2"), "the task has ended");
    assert!(warm_rows(&w, "tp-end").await.is_empty());
    assert_eq!(w.jobs.warm_starts(), 0);
}

/// A `busy` row of `sandbox` for `(conversation, task)` and its pod, owned by another process, as one left mid-call.
async fn seed_busy(w: &W, sandbox: &str, task: Option<Uuid>) -> (store::WarmRow, Uuid) {
    let manifest = kubeclaw_store::sandbox::get(&w.pool, sandbox)
        .await
        .unwrap()
        .unwrap();
    let entry = sandbox::SandboxEntry::from_manifest(&manifest)
        .unwrap()
        .with_warm_switch(true);
    let conv = turn_ctx(&w.pool, w.alice, CHAN, "c1").await.conversation.0;
    let (id, other) = (Uuid::new_v4(), Uuid::new_v4());
    let pod = format!("kc-warm-{}", &id.simple().to_string()[..12]);
    let fingerprint = entry.fingerprint();
    let row = store::start_row(
        &w.pool,
        &store::NewWarm {
            id,
            sandbox,
            principal: w.alice.0,
            conversation_id: conv,
            task_id: task,
            pod_name: &pod,
            fingerprint: &fingerprint,
            lifetime: Duration::from_secs(3600),
        },
        store::Caps {
            per_principal: 10,
            task_per_principal: 10,
            total: 100,
        },
        other,
        Duration::from_secs(3600),
    )
    .await
    .unwrap();
    w.jobs.insert_warm_pod(
        WarmPodSpec {
            pod_name: pod,
            warm_id: id,
            tool: entry.job_row("/", 60),
            lifetime: Duration::from_secs(3600),
            work: WorkSource::EmptyDir,
            mounts: Vec::new(),
            // unscoped: warm pod spec fixture
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        },
        WarmPhase::Running,
        chrono::Utc::now(),
    );
    assert!(
        store::mark_busy(&w.pool, id, other, Duration::from_secs(3600))
            .await
            .unwrap()
    );
    (row, other)
}

fn spawn_run(w: &W, ctx: TurnContext) -> tokio::task::JoinHandle<anyhow::Result<RouteOutcome>> {
    let deps = w.deps.clone();
    tokio::spawn(async move { run_turn(&deps, ctx, Some("go".into()), Vec::new()).await })
}

async fn finish(h: tokio::task::JoinHandle<anyhow::Result<RouteOutcome>>) {
    tokio::time::timeout(HANG, h)
        .await
        .expect("the turn hung")
        .unwrap()
        .expect("run_turn");
}

/// The wait counters are process-wide: the tests that make a task call wait take this, so each sees only its own wait.
static WAIT_METRICS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn a_busy_task_pod_is_waited_for_then_runs_and_the_wait_is_counted() {
    let w = world_with(script(&[("c1", "tp-wait")]), warm_settings()).await;
    add_sandbox(&w, "tp-wait", task_warm(), vec![]).await;
    let task = running_task(&w).await;
    let (row, other) = seed_busy(&w, "tp-wait", Some(task)).await;
    let _serial = WAIT_METRICS.lock().await;
    let (before, before_seconds) = (
        sandbox::warm_waits("task"),
        sandbox::warm_wait_seconds("task"),
    );
    let run = spawn_run(&w, ctx_of(&w, Some(task)).await);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(w.jobs.warm_execs(), 0, "the sibling's call is waited for");
    assert!(store::release(&w.pool, row.id, other, None).await.unwrap());
    finish(run).await;
    assert_eq!(seen(&w, "c1"), "/bin/echo x");
    assert_eq!(w.jobs.warm_execs(), 1);
    assert_eq!(w.jobs.warm_starts(), 0, "the freed pod was reused");
    assert_eq!(
        sandbox::warm_waits("task"),
        before + 1,
        "one wait, counted once"
    );
    assert!(sandbox::warm_wait_seconds("task") > before_seconds);
}

#[tokio::test]
async fn a_busy_conversation_pod_counts_its_wait_under_conversation() {
    let w = world_with(script(&[("c1", "tp-cwait")]), warm_settings()).await;
    add_sandbox(&w, "tp-cwait", conversation_warm(), vec![]).await;
    let (row, other) = seed_busy(&w, "tp-cwait", None).await;
    let before = sandbox::warm_waits("conversation");
    let run = spawn_run(&w, ctx_of(&w, None).await);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(store::release(&w.pool, row.id, other, None).await.unwrap());
    finish(run).await;
    assert_eq!(seen(&w, "c1"), "/bin/echo x");
    assert!(sandbox::warm_waits("conversation") > before);
    assert!(sandbox::warm_wait_seconds("conversation") > 0.0);
}

#[tokio::test]
async fn a_cancelled_call_deletes_the_pod_and_the_waiter_starts_a_fresh_one_on_the_same_volume() {
    let w = world_with(
        script(&[("c1", "tp-cancel"), ("c2", "tp-cancel")]),
        warm_settings(),
    )
    .await;
    task_box(&w, "tp-cancel", "tp_cancel", "/work").await;
    let task = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c1"), "/bin/echo x");
    let volume = the_volume(&w, "tp_cancel").await;
    let row = warm_id_of(&w, "tp-cancel").await;
    let pod = warm_rows(&w, "tp-cancel").await[0].4.clone();
    // A sibling's call (another process) is running in the pod when the waiter arrives.
    let other = Uuid::new_v4();
    sqlx::query(
        "UPDATE warm_sandbox SET state = 'busy', owner_instance = $2, lease_until = now() + interval '1 hour' WHERE id = $1",
    )
    .bind(row)
    .bind(other)
    .execute(&w.pool)
    .await
    .unwrap();
    let _serial = WAIT_METRICS.lock().await;
    let (before, before_seconds) = (
        sandbox::warm_waits("task"),
        sandbox::warm_wait_seconds("task"),
    );
    let run = spawn_run(&w, ctx_of(&w, Some(task)).await);
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The call holding the pod fails: its row is stopped, its pod deleted, the row removed (what `fail_row` does; the hold goes with it).
    store::mark_stopping(&w.pool, row, "failed").await.unwrap();
    w.jobs.warm_delete(&pod).await.unwrap();
    assert!(store::delete_row(&w.pool, row).await.unwrap());
    finish(run).await;
    assert_eq!(sandbox::warm_waits("task"), before + 1);
    assert!(sandbox::warm_wait_seconds("task") > before_seconds);
    assert_eq!(
        seen(&w, "c2"),
        format!("{NOTE_KEPT}\n/bin/echo x"),
        "the fresh pod notes that /work was kept"
    );
    assert_eq!(
        the_volume(&w, "tp_cancel").await.id,
        volume.id,
        "the same volume"
    );
    assert_eq!(w.jobs.pvc_names().len(), 1, "no second PVC");
    let rows = warm_rows(&w, "tp-cancel").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0].0, rows[0].2), (Some(task), 2));
    assert_eq!(w.jobs.warm_starts(), 2);
    assert_eq!(
        w.jobs.warm_pod_names(),
        [rows[0].4.clone()],
        "only the fresh pod"
    );
}

#[tokio::test]
async fn a_failed_exec_of_a_task_pod_stops_it_and_the_next_call_starts_a_fresh_one() {
    let w = world_with(
        script(&[("c1", "tp-fail"), ("c2", "tp-fail")]),
        warm_settings(),
    )
    .await;
    add_sandbox(&w, "tp-fail", task_warm(), vec![]).await;
    let task = running_task(&w).await;
    w.jobs
        .script_warm_exec(Err(WarmExecError::Connection(anyhow::anyhow!("gone"))));
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c1"), "the sandbox connection failed");
    assert!(warm_rows(&w, "tp-fail").await.is_empty());
    assert!(w.jobs.warm_pod_names().is_empty(), "the pod was deleted");
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(
        seen(&w, "c2"),
        "(a new sandbox was started; earlier files in /work are gone)\n/bin/echo x"
    );
    assert_eq!(warm_rows(&w, "tp-fail").await[0].2, 2);
}

#[tokio::test]
async fn the_state_sentence_of_a_task_sandbox_says_in_this_task() {
    let w = world().await;
    let manifest = Some(json!({"idle_seconds": 900, "max_seconds": 86400, "scope": "task"}));
    add_sandbox(&w, "tp-sentence", manifest, vec![]).await;
    add_sandbox(&w, "tp-sentence-conv", conversation_warm(), vec![]).await;
    let task = running_task(&w).await;
    let run = ctx_of(&w, Some(task)).await;
    let (desc, _) = listing(&w, &run, true, true).await.unwrap();
    assert!(
        desc.contains("Files in /work persist between calls in this task (up to 15 min idle, 24 h total); processes do not."),
        "{desc}"
    );
    assert!(
        desc.contains("persist between calls in this conversation (up to 15 min idle, 1 h total)"),
        "{desc}"
    );
}

#[tokio::test]
async fn a_capability_child_runs_sandbox_pod_belongs_to_the_parent_task() {
    use common::cbr_world as cbr;
    let sandbox_call = vec![
        call(
            "s1",
            json!({"sandbox": "tp-child", "argv": ["/bin/echo", "x"]}),
        ),
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ];
    let w = cbr::world_opts(cbr::Opts {
        events: vec![sandbox_call, cbr::reply("REPORT"), cbr::reply("FOLLOW-UP")],
        sandbox_exec: true,
        sandbox_warm: Some(warm_settings()),
        ..cbr::Opts::default()
    })
    .await;
    kubeclaw_store::sandbox::put(
        &w.pool,
        &SandboxManifest {
            name: "tp-child".into(),
            image: IMAGE.into(),
            description: "the tp-child sandbox".into(),
            commands: json!({"mode": "any"}),
            network: "none".into(),
            credentials: vec![],
            runtime_class: None,
            limits: json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256}),
            approval: "never".into(),
            warm: task_warm(),
            run_as: None,
            volumes: vec![],
            export: true,
        },
    )
    .await
    .unwrap();
    grant_both(&w.pool, &w.alice, "chan-1", "sandbox:tp-child").await;
    let mut profile = cbr::general();
    profile.tools = vec![SANDBOX_EXEC_TOOL.to_string()];
    kubeclaw_store::agent_profile::put(&w.pool, &profile)
        .await
        .unwrap();
    let mut request = cbr::request(&w, "scan");
    request.approvals = true;
    let run = match cbr::start(&w, request).await {
        kubeclaw_coordinator::turn::agent::capability_bg::BackgroundRunOutcome::Started(r) => {
            r.run.row.id
        }
        other => panic!("the child did not start: {other:?}"),
    };
    let tools: Value = sqlx::query_scalar("SELECT effective_tools FROM agent_run WHERE id = $1")
        .bind(run)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        tools,
        json!([SANDBOX_EXEC_TOOL]),
        "admission offered the run the task sandbox"
    );
    cbr::run_pending(&w).await;
    let rows: Vec<(Option<Uuid>, String)> =
        sqlx::query_as("SELECT task_id, state FROM warm_sandbox WHERE sandbox = 'tp-child'")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [(Some(w.parent.id.0), "ready".to_string())],
        "the pod belongs to the PARENT task, not to the child's own task {run}"
    );
    assert_eq!(w.jobs.warm_starts(), 1);
}

#[tokio::test]
async fn a_first_use_task_pod_pre_approves_its_own_tasks_commands_only() {
    let w = world_with(script(&[("c1", "tp-first")]), warm_settings()).await;
    add_sandbox(&w, "tp-first", task_warm(), vec![]).await;
    let mut manifest = kubeclaw_store::sandbox::get(&w.pool, "tp-first")
        .await
        .unwrap()
        .unwrap();
    manifest.approval = "first_use".into();
    kubeclaw_store::sandbox::put(&w.pool, &manifest)
        .await
        .unwrap();
    let task = running_task(&w).await;
    // A ready pod of this task that already ran `/bin/echo` approved: the call skips the gate (no approval is asked).
    let (row, other) = seed_busy(&w, "tp-first", Some(task)).await;
    assert!(store::release(&w.pool, row.id, other, Some("/bin/echo"))
        .await
        .unwrap());
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c1"), "/bin/echo x");
    let asked: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_request")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(asked, 0);
    assert_eq!(w.jobs.warm_starts(), 0, "the seeded pod ran the call");
}

/// A world whose model starts a `general` run (a profile naming the sandbox tool) and that holds the task sandbox `name`.
async fn agent_world(script: Vec<Vec<StreamEvent>>, name: &str) -> W {
    let w = bare_agent_world(script, &[SANDBOX_EXEC_TOOL]).await;
    add_sandbox(&w, name, task_warm(), vec![]).await;
    w
}

/// A world whose `general` profile selects `profile_tools`; no sandbox or tool of its own.
async fn bare_agent_world(script: Vec<Vec<StreamEvent>>, profile_tools: &[&str]) -> W {
    let w = world_with(script, warm_settings()).await;
    for r in [
        "tool:kubeclaw/start_agent",
        "tool:kubeclaw/run_agent",
        "agent:general",
    ] {
        grant_both(&w.pool, &w.alice, CHAN, r).await;
    }
    let mut profile = common::cbr_world::general();
    profile.tools = profile_tools.iter().map(|t| t.to_string()).collect();
    kubeclaw_store::agent_profile::put(&w.pool, &profile)
        .await
        .unwrap();
    w
}

fn tool_use(id: &str, name: &str, args: Value) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args,
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ]
}

async fn run_effective_tools(w: &W) -> Vec<Value> {
    sqlx::query_scalar("SELECT effective_tools FROM agent_run ORDER BY created_at")
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_model_started_background_run_is_offered_the_task_sandbox_and_its_pod_belongs_to_its_own_task(
) {
    let reply = |t: &str| {
        vec![
            StreamEvent::TextDelta(t.into()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ]
    };
    let w = agent_world(
        vec![
            tool_use(
                "s1",
                "kubeclaw/start_agent",
                json!({"profile": "general", "task": "scan"}),
            ),
            reply("started"),
            tool_use(
                "r1",
                SANDBOX_EXEC_TOOL,
                json!({"sandbox": "tp-model", "argv": ["/bin/echo", "x"]}),
            ),
            reply("REPORT"),
            reply("follow-up"),
            reply("follow-up"),
        ],
        "tp-model",
    )
    .await;
    run_in(&w, ctx_of(&w, None).await).await;
    assert_eq!(run_effective_tools(&w).await, [json!([SANDBOX_EXEC_TOOL])]);
    kubeclaw_coordinator::task::agent_pass(&w.deps).await;
    tokio::time::timeout(HANG, w.deps.background.wait_agents_idle())
        .await
        .expect("the run drains");
    let run: Uuid = sqlx::query_scalar("SELECT id FROM agent_run")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let rows: Vec<Option<Uuid>> =
        sqlx::query_scalar("SELECT task_id FROM warm_sandbox WHERE sandbox = 'tp-model'")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [Some(run)],
        "a model-started run's task is its own id"
    );
}

#[tokio::test]
async fn a_foreground_run_is_not_offered_the_task_sandbox() {
    let reply = |t: &str| {
        vec![
            StreamEvent::TextDelta(t.into()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ]
    };
    let w = agent_world(
        vec![
            tool_use(
                "s1",
                "kubeclaw/run_agent",
                json!({"profile": "general", "task": "scan"}),
            ),
            reply("REPORT"),
            reply("done"),
        ],
        "tp-fg",
    )
    .await;
    run_in(&w, ctx_of(&w, None).await).await;
    assert_eq!(
        run_effective_tools(&w).await,
        [json!([])],
        "a foreground run has no scope task"
    );
    assert_eq!(w.jobs.warm_starts(), 0);
}

// ---------- the admission override grants nothing by itself ----------

fn start_script() -> Vec<Vec<StreamEvent>> {
    vec![
        tool_use(
            "s1",
            "kubeclaw/start_agent",
            json!({"profile": "general", "task": "scan"}),
        ),
        vec![
            StreamEvent::TextDelta("started".into()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ],
    ]
}

/// The tools a model-started background run is admitted with.
async fn started_tools(w: &W) -> Vec<Value> {
    run_in(w, ctx_of(w, None).await).await;
    run_effective_tools(w).await
}

/// A capability's background child run in a world where the sandbox `tp-neg` is task-scoped; `grant` is the user's `invoke sandbox:tp-neg`.
async fn capability_child_tools(profile_tools: &[&str], grant: bool) -> Value {
    use common::cbr_world as cbr;
    let w = cbr::world_opts(cbr::Opts {
        events: vec![cbr::reply("REPORT"), cbr::reply("FOLLOW-UP")],
        sandbox_exec: true,
        sandbox_warm: Some(warm_settings()),
        ..cbr::Opts::default()
    })
    .await;
    let manifest = SandboxManifest {
        name: "tp-neg".into(),
        image: IMAGE.into(),
        description: "a sandbox".into(),
        commands: json!({"mode": "any"}),
        network: "none".into(),
        credentials: vec![],
        runtime_class: None,
        limits: json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256}),
        approval: "never".into(),
        warm: task_warm(),
        run_as: None,
        volumes: vec![],
        export: true,
    };
    kubeclaw_store::sandbox::put(&w.pool, &manifest)
        .await
        .unwrap();
    if grant {
        grant_both(&w.pool, &w.alice, "chan-1", "sandbox:tp-neg").await;
    }
    let mut profile = cbr::general();
    profile.tools = profile_tools.iter().map(|t| t.to_string()).collect();
    kubeclaw_store::agent_profile::put(&w.pool, &profile)
        .await
        .unwrap();
    let mut request = cbr::request(&w, "scan");
    request.approvals = true;
    let run = cbr::started(cbr::start(&w, request).await).run.row.id;
    sqlx::query_scalar("SELECT effective_tools FROM agent_run WHERE id = $1")
        .bind(run)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_capability_child_is_offered_the_task_sandbox_only_with_the_profile_item_and_the_grant() {
    assert_eq!(
        capability_child_tools(&[SANDBOX_EXEC_TOOL], true).await,
        json!([SANDBOX_EXEC_TOOL]),
        "twin: the profile names it and the user holds the grant"
    );
    assert_eq!(
        capability_child_tools(&["plain"], true).await,
        json!(["plain"]),
        "a profile that does not name the sandbox tool is not offered it"
    );
    assert_eq!(
        capability_child_tools(&[SANDBOX_EXEC_TOOL], false).await,
        json!([]),
        "without `invoke sandbox:<name>` it is not offered"
    );
}

#[tokio::test]
async fn a_model_started_run_gets_no_task_sandbox_the_profile_does_not_name_or_the_user_lacks() {
    let w = bare_agent_world(start_script(), &["plain"]).await;
    add_sandbox(&w, "tp-neg-profile", task_warm(), vec![]).await;
    assert_eq!(
        started_tools(&w).await,
        [json!([])],
        "the profile does not name the sandbox tool"
    );

    let w = bare_agent_world(start_script(), &[SANDBOX_EXEC_TOOL]).await;
    add_sandbox_with(&w, "tp-neg-grant", task_warm(), vec![], false, true).await;
    assert_eq!(
        started_tools(&w).await,
        [json!([])],
        "the user lacks invoke sandbox:<name>"
    );

    let w = bare_agent_world(start_script(), &[SANDBOX_EXEC_TOOL]).await;
    add_sandbox(&w, "tp-neg-twin", task_warm(), vec![]).await;
    assert_eq!(
        started_tools(&w).await,
        [json!([SANDBOX_EXEC_TOOL])],
        "twin: named and granted"
    );
}

#[tokio::test]
async fn a_task_volume_class_the_user_lacks_hides_its_sandbox_and_its_tool_from_a_started_run() {
    let w = bare_agent_world(start_script(), &[SANDBOX_EXEC_TOOL, "tp-vtool"]).await;
    put_task_class(&w, "tp_neg_cls").await;
    let volumes = vec![decl("tp_neg_cls", "/data")];
    add_sandbox_with(&w, "tp-neg-vol", None, volumes.clone(), true, false).await;
    add_tool_with(&w, "tp-vtool", &volumes, false).await;
    assert_eq!(
        started_tools(&w).await,
        [json!([])],
        "no invoke volume:<class>: neither is offered"
    );

    let w = bare_agent_world(start_script(), &[SANDBOX_EXEC_TOOL, "tp-vtool"]).await;
    put_task_class(&w, "tp_neg_cls2").await;
    let volumes = vec![decl("tp_neg_cls2", "/data")];
    add_sandbox_with(&w, "tp-neg-vol2", None, volumes.clone(), true, true).await;
    add_tool_with(&w, "tp-vtool", &volumes, true).await;
    let tools = started_tools(&w).await;
    assert!(
        tools[0]
            .as_array()
            .unwrap()
            .contains(&json!(SANDBOX_EXEC_TOOL)),
        "twin: with the class granted the sandbox is offered: {tools:?}"
    );
}

// ---------- volumes on task pods ----------

const NOTE_KEPT: &str =
    "(a new sandbox was started; earlier processes are gone; files in /work are kept)";
const NOTE_GONE: &str = "(a new sandbox was started; earlier files in /work are gone)";

/// A task sandbox mounting the task class `class` at `path`, both registered and granted.
async fn task_box(w: &W, name: &str, class: &str, path: &str) {
    put_task_class(w, class).await;
    add_sandbox(w, name, task_warm(), vec![decl(class, path)]).await;
}

async fn the_volume(w: &W, class: &str) -> VolumeRow {
    let all = rows(w, class).await;
    assert_eq!(all.len(), 1, "{all:?}");
    all.into_iter().next().unwrap()
}

/// The id of the newest warm row of `sandbox`.
async fn warm_id_of(w: &W, sandbox: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT id FROM warm_sandbox WHERE sandbox = $1 ORDER BY created_at DESC, id LIMIT 1",
    )
    .bind(sandbox)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

/// The volume is `ready` with no holder and no lease.
async fn assert_released(w: &W, id: Uuid, what: &str) {
    let v = vol::get_instance(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(
        (
            v.state.as_str(),
            v.holder_warm_id,
            v.owner_instance,
            v.lease_until
        ),
        ("ready", None, None, None),
        "{what}"
    );
}

async fn backdate(w: &W, sandbox: &str) {
    sqlx::query(
        "UPDATE warm_sandbox SET last_used_at = now() - interval '2 hours' WHERE sandbox = $1",
    )
    .bind(sandbox)
    .execute(&w.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn the_first_call_creates_provisions_and_holds_the_task_volume_and_mounts_it_at_work() {
    let lease = Duration::from_millis(900);
    let w = world_leased(script(&[("c1", "tv-first")]), warm_settings(), Some(lease)).await;
    task_box(&w, "tv-first", "tv_first", "/work").await;
    let task = running_task(&w).await;
    let (desc, _) = listing(&w, &ctx_of(&w, Some(task)).await, true, true)
        .await
        .unwrap();
    assert!(
        desc.contains(
            "Processes do not persist between calls; files in /work persist for this task."
        ),
        "{desc}"
    );
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c1"), "/bin/echo x");
    let pods = w.jobs.warm_pod_names();
    assert_eq!(pods.len(), 1);
    let spec = w.jobs.warm_pod_spec(&pods[0]).unwrap();
    let v = the_volume(&w, "tv_first").await;
    assert_eq!(spec.work, WorkSource::Pvc);
    assert_eq!(
        spec.mounts,
        vec![VolumeMount {
            claim: v.pvc_name.clone(),
            path: "/work".into(),
            read_only: false,
            volume_id: Some(v.id)
        }]
    );
    assert_eq!(spec.warm_id, warm_id_of(&w, "tv-first").await);
    assert_eq!(
        (
            v.state.as_str(),
            v.holder_warm_id,
            v.owner_instance,
            v.lease_until
        ),
        ("busy", Some(spec.warm_id), None, None)
    );
    assert!(v.provisioned_at.is_some());
    assert_eq!(w.jobs.pvc_names(), vec![v.pvc_name.clone()]);
    // The lease is only 900 ms: the volume is held by the pod row, not by a per-call lease that would lapse.
}

#[tokio::test]
async fn deployment_volumes_mount_read_only_and_unleased_on_a_task_pod() {
    let w = world_with(script(&[("c1", "tv-dep")]), warm_settings()).await;
    put_task_class(&w, "tv_dep_task").await;
    let mut dep = task_class("tv_dep_ref");
    dep.scope = "deployment".into();
    dep.size_mib = None;
    dep.claim = Some("tv-ref-data".into());
    vol::put_class(&w.pool, &dep).await.unwrap();
    add_sandbox(
        &w,
        "tv-dep",
        task_warm(),
        vec![decl("tv_dep_ref", "/ref"), decl("tv_dep_task", "/work")],
    )
    .await;
    let task = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c1"), "/bin/echo x");
    let spec = w.jobs.warm_pod_spec(&w.jobs.warm_pod_names()[0]).unwrap();
    let v = the_volume(&w, "tv_dep_task").await;
    assert_eq!(
        spec.mounts,
        vec![
            VolumeMount {
                claim: "tv-ref-data".into(),
                path: "/ref".into(),
                read_only: true,
                volume_id: None
            },
            VolumeMount {
                claim: v.pvc_name.clone(),
                path: "/work".into(),
                read_only: false,
                volume_id: Some(v.id)
            },
        ],
        "declaration order; the deployment claim read-only and unlabelled"
    );
    assert!(rows(&w, "tv_dep_ref").await.is_empty(), "no row, no lease");
    assert_eq!(w.jobs.pvc_names().len(), 1, "no PVC for a deployment claim");
}

#[tokio::test]
async fn an_idle_reap_keeps_the_volume_and_the_next_call_starts_a_new_pod_with_the_volume_aware_note(
) {
    let w = world_with(
        script(&[
            ("c1", "tv-note"),
            ("c2", "tv-note"),
            ("c3", "tv-note-b"),
            ("c4", "tv-note-b"),
        ]),
        warm_settings(),
    )
    .await;
    task_box(&w, "tv-note", "tv_note", "/work").await;
    task_box(&w, "tv-note-b", "tv_note_b", "/data").await;
    let task = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let first = the_volume(&w, "tv_note").await;
    backdate(&w, "tv-note").await;
    sweep_once(&w.deps).await.unwrap();
    assert!(
        warm_rows(&w, "tv-note").await.is_empty(),
        "the pod is reaped"
    );
    assert!(w.jobs.warm_pod_names().is_empty());
    assert_released(&w, first.id, "the idle reap releases the hold").await;

    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c2"), format!("{NOTE_KEPT}\n/bin/echo x"));
    assert_eq!(warm_rows(&w, "tv-note").await[0].2, 2);
    assert_eq!(the_volume(&w, "tv_note").await.id, first.id, "the same row");
    assert_eq!(w.jobs.pvc_names().len(), 1, "no second PVC");

    // A volume that is not at /work keeps /work fresh: the old note.
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    backdate(&w, "tv-note-b").await;
    sweep_once(&w.deps).await.unwrap();
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c4"), format!("{NOTE_GONE}\n/bin/echo x"));
}

#[tokio::test]
async fn the_start_reaps_a_stopping_holder_inline_and_creates_no_pod_while_the_hold_is_unreleased()
{
    let w = world_with(
        script(&[("c1", "tv-stop"), ("c2", "tv-stop"), ("c3", "tv-stop")]),
        warm_settings(),
    )
    .await;
    task_box(&w, "tv-stop", "tv_stop", "/work").await;
    let task = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let v = the_volume(&w, "tv_stop").await;
    let holder = warm_id_of(&w, "tv-stop").await;
    assert!(store::mark_stopping(&w.pool, holder, "idle").await.unwrap());

    // The old pod still mounts the volume: nothing is started while the hold is unreleased.
    w.jobs.set_pods_with_volume(v.id, 1);
    let started = std::time::Instant::now();
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c2"), "the sandbox could not be started");
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "the start waited"
    );
    assert_eq!(w.jobs.warm_starts(), 1, "no second pod");
    assert_eq!(
        vol::get_instance(&w.pool, v.id)
            .await
            .unwrap()
            .unwrap()
            .holder_warm_id,
        Some(holder)
    );

    // The pod terminates: the start reaps the holder inline and goes on.
    w.jobs.set_pods_with_volume_clearing(v.id, 1, 1);
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c3"), format!("{NOTE_KEPT}\n/bin/echo x"));
    assert_eq!(w.jobs.warm_starts(), 2);
    let new = warm_id_of(&w, "tv-stop").await;
    assert_ne!(new, holder);
    assert_eq!(
        vol::get_instance(&w.pool, v.id)
            .await
            .unwrap()
            .unwrap()
            .holder_warm_id,
        Some(new)
    );
}

#[tokio::test]
async fn a_live_holder_of_another_sandbox_fails_fast_volume_in_use_by_sandbox_name() {
    let w = world_with(
        script(&[("c1", "tv-use-a"), ("c2", "tv-use-b")]),
        warm_settings(),
    )
    .await;
    put_task_class(&w, "tv_use").await;
    put_task_class(&w, "tv_use_other").await;
    add_sandbox(&w, "tv-use-a", task_warm(), vec![decl("tv_use", "/work")]).await;
    add_sandbox(
        &w,
        "tv-use-b",
        task_warm(),
        vec![decl("tv_use_other", "/other"), decl("tv_use", "/work")],
    )
    .await;
    let task = running_task(&w).await;
    // The other class already has a row (leased and released by an earlier per-call use).
    drop(
        prepare(
            &w,
            &ctx_of(&w, Some(task)).await,
            &[decl("tv_use_other", "/o")],
        )
        .await
        .map_err(|e| e.text)
        .unwrap(),
    );
    let other = the_volume(&w, "tv_use_other").await;
    wait_state(&w, other.id, "ready").await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c1"), "/bin/echo x");

    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c2"), "volume in use by sandbox tv-use-a");
    assert!(warm_rows(&w, "tv-use-b").await.is_empty(), "no row");
    assert_eq!(w.jobs.warm_starts(), 1, "no pod");
    wait_state(&w, other.id, "ready").await;
    assert_released(&w, other.id, "the other volume of the refused start").await;
    let held = the_volume(&w, "tv_use").await;
    assert_eq!(held.holder_warm_id, Some(warm_id_of(&w, "tv-use-a").await));
}

#[tokio::test]
async fn a_live_holder_of_the_same_key_loops_back_to_claim_instead_of_failing() {
    let w = world_with(script(&[("c1", "tv-same")]), warm_settings()).await;
    task_box(&w, "tv-same", "tv_same", "/work").await;
    let task = running_task(&w).await;
    // The volume is leased per call by someone else when the call starts.
    let held = prepare(
        &w,
        &ctx_of(&w, Some(task)).await,
        &[decl("tv_same", "/work")],
    )
    .await
    .map_err(|e| e.text)
    .unwrap()
    .unwrap();
    let v = the_volume(&w, "tv_same").await;
    let run = spawn_run(&w, ctx_of(&w, Some(task)).await);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!run.is_finished(), "the call waits for the lease");

    // A sibling of the same key wins the start: its pod holds the volume.
    let manifest = kubeclaw_store::sandbox::get(&w.pool, "tv-same")
        .await
        .unwrap()
        .unwrap();
    let entry = sandbox::SandboxEntry::from_manifest(&manifest)
        .unwrap()
        .with_warm_switch(true);
    let conv = turn_ctx(&w.pool, w.alice, CHAN, "c1").await.conversation.0;
    let (id, other, lease) = (Uuid::new_v4(), Uuid::new_v4(), Duration::from_secs(3600));
    let pod = format!("kc-warm-{}", &id.simple().to_string()[..12]);
    let fingerprint = entry.fingerprint();
    store::start_row_with_holds(
        &w.pool,
        &store::NewWarm {
            id,
            sandbox: "tv-same",
            principal: w.alice.0,
            conversation_id: conv,
            task_id: Some(task),
            pod_name: &pod,
            fingerprint: &fingerprint,
            lifetime: lease,
        },
        store::Caps {
            per_principal: 10,
            task_per_principal: 10,
            total: 100,
        },
        other,
        lease,
        &store::Holds {
            volumes: &held.ids(),
            owner: held.owner(),
        },
    )
    .await
    .unwrap();
    let mut held = held;
    held.handed_over();
    drop(held);
    w.jobs.insert_warm_pod(
        WarmPodSpec {
            pod_name: pod.clone(),
            warm_id: id,
            tool: entry.job_row("/", 60),
            lifetime: lease,
            work: WorkSource::Pvc,
            mounts: vec![VolumeMount {
                claim: v.pvc_name.clone(),
                path: "/work".into(),
                read_only: false,
                volume_id: Some(v.id),
            }],
            // unscoped: warm pod spec fixture
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        },
        WarmPhase::Running,
        chrono::Utc::now(),
    );
    assert!(store::mark_busy(&w.pool, id, other, lease).await.unwrap());
    assert!(store::release(&w.pool, id, other, None).await.unwrap());

    finish(run).await;
    assert_eq!(seen(&w, "c1"), "/bin/echo x");
    assert_eq!(
        w.jobs.warm_starts(),
        0,
        "the call claimed the sibling's pod"
    );
    assert_eq!(w.jobs.warm_exec_log()[0].0, pod);
}

#[tokio::test]
async fn every_stop_path_releases_the_hold() {
    let names = [
        "a-idle",
        "b-4xx",
        "c-unknown",
        "d-lapse",
        "e-end",
        "f-fp",
        "g-missing",
    ];
    // The model calls, in order: the lapse case drives the store directly, and the fingerprint case calls twice.
    let order = [
        "a-idle",
        "b-4xx",
        "c-unknown",
        "e-end",
        "f-fp",
        "f-fp",
        "g-missing",
    ];
    let calls: Vec<(String, String)> = order
        .iter()
        .enumerate()
        .map(|(i, n)| (format!("c{}", i + 1), format!("tv-stop-{n}")))
        .collect();
    let pairs: Vec<(&str, &str)> = calls
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let w = world_with(script(&pairs), warm_settings()).await;
    for n in names {
        task_box(
            &w,
            &format!("tv-stop-{n}"),
            &format!("tv_stop_{}", n[2..].replace('-', "_")),
            "/work",
        )
        .await;
    }
    let class = |n: &str| format!("tv_stop_{}", n[2..].replace('-', "_"));
    let task = running_task(&w).await;

    // (a) the idle reap.
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let v = the_volume(&w, &class("a-idle")).await;
    backdate(&w, "tv-stop-a-idle").await;
    sweep_once(&w.deps).await.unwrap();
    assert_released(&w, v.id, "idle reap").await;

    // (b) a definitive refusal of the pod start.
    w.jobs.set_warm_start_forbidden(true);
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    w.jobs.set_warm_start_forbidden(false);
    let v = the_volume(&w, &class("b-4xx")).await;
    assert!(warm_rows(&w, "tv-stop-b-4xx").await.is_empty());
    assert_released(&w, v.id, "a refused start").await;

    // (c) a start failure that may have left a pod.
    w.jobs.set_warm_start_fails(true);
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    w.jobs.set_warm_start_fails(false);
    let v = the_volume(&w, &class("c-unknown")).await;
    assert!(warm_rows(&w, "tv-stop-c-unknown").await.is_empty());
    assert_released(&w, v.id, "a failed start").await;

    // (d) the lease of a `starting` row that already holds lapses (the coordinator died between the conversion and the pod).
    let ctx = ctx_of(&w, Some(task)).await;
    let held = prepare(&w, &ctx, &[decl(&class("d-lapse"), "/work")])
        .await
        .map_err(|e| e.text)
        .unwrap()
        .unwrap();
    let v = the_volume(&w, &class("d-lapse")).await;
    let id = Uuid::new_v4();
    let fingerprint = "fp";
    store::start_row_with_holds(
        &w.pool,
        &store::NewWarm {
            id,
            sandbox: "tv-stop-d-lapse",
            principal: w.alice.0,
            conversation_id: ctx.conversation.0,
            task_id: Some(task),
            pod_name: "kc-warm-lapse",
            fingerprint,
            lifetime: Duration::from_secs(3600),
        },
        store::Caps {
            per_principal: 10,
            task_per_principal: 10,
            total: 100,
        },
        Uuid::new_v4(),
        Duration::from_millis(1),
        &store::Holds {
            volumes: &held.ids(),
            owner: held.owner(),
        },
    )
    .await
    .unwrap();
    let mut held = held;
    held.handed_over();
    drop(held);
    tokio::time::sleep(Duration::from_millis(50)).await;
    sweep_once(&w.deps).await.unwrap();
    assert!(warm_rows(&w, "tv-stop-d-lapse").await.is_empty());
    assert_released(&w, v.id, "a lapsed starting row").await;

    // (e) the task ends.
    let ending = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(ending)).await).await;
    let v = the_volume(&w, &class("e-end")).await;
    end_task(&w, ending).await;
    assert_eq!(store::stop_task_ended(&w.pool).await.unwrap().len(), 1);
    sweep_once(&w.deps).await.unwrap();
    assert!(warm_rows(&w, "tv-stop-e-end").await.is_empty());
    assert_released(&w, v.id, "task end").await;

    // (f) the fingerprint changes: the old row is reaped and the new pod holds the volume.
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let v = the_volume(&w, &class("f-fp")).await;
    let old = warm_id_of(&w, "tv-stop-f-fp").await;
    let changed = Some(json!({"idle_seconds": 600, "max_seconds": 3600, "scope": "task"}));
    add_sandbox(
        &w,
        "tv-stop-f-fp",
        changed,
        vec![decl(&class("f-fp"), "/work")],
    )
    .await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let new = warm_id_of(&w, "tv-stop-f-fp").await;
    assert_ne!(new, old);
    assert_eq!(warm_rows(&w, "tv-stop-f-fp").await.len(), 1);
    let held = vol::get_instance(&w.pool, v.id).await.unwrap().unwrap();
    assert_eq!(
        held.holder_warm_id,
        Some(new),
        "the old hold was released and the new pod holds it"
    );

    // (g) the pod vanished: the sweep marks the row failed and reaps it.
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let v = the_volume(&w, &class("g-missing")).await;
    let pod = warm_rows(&w, "tv-stop-g-missing").await[0].4.clone();
    sqlx::query("UPDATE warm_sandbox SET created_at = now() - interval '5 minutes' WHERE sandbox = 'tv-stop-g-missing'")
        .execute(&w.pool)
        .await
        .unwrap();
    w.jobs.warm_delete(&pod).await.unwrap();
    sweep_once(&w.deps).await.unwrap();
    assert!(warm_rows(&w, "tv-stop-g-missing").await.is_empty());
    assert_released(&w, v.id, "a failed row").await;
}

#[tokio::test]
async fn the_reap_waits_while_pods_with_volume_is_non_zero_and_checks_twice_one_second_apart() {
    let w = world_with(
        script(&[("c1", "tv-reap"), ("c2", "tv-reap-plain")]),
        warm_settings(),
    )
    .await;
    task_box(&w, "tv-reap", "tv_reap", "/work").await;
    add_sandbox(&w, "tv-reap-plain", task_warm(), vec![]).await;
    let task = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let v = the_volume(&w, "tv_reap").await;
    let id = warm_id_of(&w, "tv-reap").await;
    assert!(store::mark_stopping(&w.pool, id, "idle").await.unwrap());
    w.jobs.set_pods_with_volume_clearing(v.id, 1, 1);

    sweep_once(&w.deps).await.unwrap();
    assert_eq!(
        warm_rows(&w, "tv-reap").await[0].1,
        "stopping",
        "the pod still mounts the volume"
    );
    assert_eq!(
        vol::get_instance(&w.pool, v.id)
            .await
            .unwrap()
            .unwrap()
            .holder_warm_id,
        Some(id)
    );
    let started = std::time::Instant::now();
    sweep_once(&w.deps).await.unwrap();
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "two zero answers one second apart"
    );
    assert!(warm_rows(&w, "tv-reap").await.is_empty());
    assert_released(&w, v.id, "after the second zero").await;

    // A row without holds keeps the single pod check: the volume-aware count is never asked.
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let plain = warm_id_of(&w, "tv-reap-plain").await;
    assert!(store::mark_stopping(&w.pool, plain, "idle").await.unwrap());
    let asked = w.jobs.pods_with_volume_calls();
    sweep_once(&w.deps).await.unwrap();
    assert_eq!(w.jobs.pods_with_volume_calls(), asked);
    assert!(warm_rows(&w, "tv-reap-plain").await.is_empty());
}

#[tokio::test]
async fn key_isolation_across_users_conversations_tasks_and_sandboxes() {
    let w = world_with(
        script(&[
            ("c1", "tv-iso"),
            ("c2", "tv-iso"),
            ("c3", "tv-iso"),
            ("c4", "tv-iso"),
            ("c5", "tv-iso-2"),
        ]),
        warm_settings(),
    )
    .await;
    task_box(&w, "tv-iso", "tv_iso", "/work").await;
    add_sandbox(&w, "tv-iso-2", task_warm(), vec![decl("tv_iso", "/work")]).await;
    let bob = insert_user(&w.pool, "bob").await;
    for r in ["sandbox:tv-iso", "volume:tv_iso"] {
        grant_both(&w.pool, &bob, CHAN, r).await;
    }
    let (t1, t2) = (running_task(&w).await, running_task(&w).await);
    let t3 = running_task_of(&w, w.alice, "c2").await;
    let t4 = running_task_of(&w, bob, "c1").await;
    let agent = |ctx: TurnContext, task: Uuid| TurnContext {
        kind: TurnKind::AgentRun {
            run: Uuid::new_v4(),
            user_present: true,
            depth: 0,
            nest: false,
            scope_task: Some(task),
            budget_root: None,
        },
        native_identity: Some("native".into()),
        ..ctx
    };
    run_in(&w, ctx_of(&w, Some(t1)).await).await;
    run_in(&w, ctx_of(&w, Some(t2)).await).await;
    run_in(&w, agent(turn_ctx(&w.pool, w.alice, CHAN, "c2").await, t3)).await;
    run_in(&w, agent(turn_ctx(&w.pool, bob, CHAN, "c1").await, t4)).await;
    for id in ["c1", "c2", "c3", "c4"] {
        assert_eq!(seen(&w, id), "/bin/echo x");
    }
    let facts = warm_rows(&w, "tv-iso").await;
    assert_eq!(facts.len(), 4, "{facts:?}");
    let vols = rows(&w, "tv_iso").await;
    assert_eq!(vols.len(), 4, "one volume per user, conversation and task");
    let mut held: Vec<Option<Uuid>> = vols.iter().map(|v| v.holder_warm_id).collect();
    held.sort();
    held.dedup();
    assert_eq!(held.len(), 4, "every volume has its own holder");
    let mut tasks: Vec<_> = vols.iter().map(|v| v.task_id).collect();
    tasks.sort();
    tasks.dedup();
    assert_eq!(tasks.len(), 4);
    assert_eq!(w.jobs.pvc_names().len(), 4);

    // Another sandbox of the same task never shares the pod or the volume.
    run_in(&w, ctx_of(&w, Some(t1)).await).await;
    assert_eq!(seen(&w, "c5"), "volume in use by sandbox tv-iso");
    assert!(warm_rows(&w, "tv-iso-2").await.is_empty());
    assert_eq!(rows(&w, "tv_iso").await.len(), 4);
}

#[tokio::test]
async fn three_tasks_at_default_caps_each_get_a_pod_and_a_volume() {
    let settings = SandboxWarm {
        per_principal: 2,
        ..warm_settings()
    };
    let w = world_with(
        script(&[
            ("c1", "tv-conv-a"),
            ("c2", "tv-conv-b"),
            ("c3", "tv-cap"),
            ("c4", "tv-cap"),
            ("c5", "tv-cap"),
        ]),
        settings,
    )
    .await;
    for (name, class) in [("tv-conv-a", "tv_cv_a"), ("tv-conv-b", "tv_cv_b")] {
        let mut c = task_class(class);
        c.scope = "conversation".into();
        c.idle_days = Some(30);
        vol::put_class(&w.pool, &c).await.unwrap();
        add_sandbox(&w, name, conversation_warm(), vec![]).await;
        grant_both(&w.pool, &w.alice, CHAN, &format!("volume:{class}")).await;
        drop(
            prepare(&w, &ctx_of(&w, None).await, &[decl(class, "/v")])
                .await
                .map_err(|e| e.text)
                .unwrap(),
        );
    }
    task_box(&w, "tv-cap", "tv_cap", "/work").await;
    run_in(&w, ctx_of(&w, None).await).await;
    run_in(&w, ctx_of(&w, None).await).await;
    assert_eq!(w.jobs.warm_starts(), 2, "two conversation pods");
    let tasks = [
        running_task(&w).await,
        running_task_of(&w, w.alice, "c2").await,
        running_task_of(&w, w.alice, "c3").await,
    ];
    for (i, t) in tasks.into_iter().enumerate() {
        let mut ctx = ctx_of(&w, Some(t)).await;
        ctx.conversation = turn_ctx(&w.pool, w.alice, CHAN, &format!("c{}", i + 1))
            .await
            .conversation;
        run_in(&w, ctx).await;
        assert_eq!(seen(&w, &format!("c{}", i + 3)), "/bin/echo x");
    }
    assert_eq!(rows(&w, "tv_cap").await.len(), 3);
    assert_eq!(warm_rows(&w, "tv-cap").await.len(), 3);
    assert_eq!(w.jobs.warm_starts(), 5);
}

#[tokio::test]
async fn a_class_rescoped_away_from_task_and_deployment_fails_closed_at_start() {
    let w = world_with(
        script(&[("c1", "tv-rescope-a"), ("c2", "tv-rescope-b")]),
        warm_settings(),
    )
    .await;
    for (name, class, scope) in [
        ("tv-rescope-a", "tv_rs_a", "conversation"),
        ("tv-rescope-b", "tv_rs_b", "principal"),
    ] {
        task_box(&w, name, class, "/work").await;
        // No instance exists yet, so the class may change scope after the sandbox was registered.
        let mut c = task_class(class);
        c.scope = scope.into();
        c.idle_days = Some(30);
        vol::put_class(&w.pool, &c).await.unwrap();
    }
    let task = running_task(&w).await;
    for id in ["c1", "c2"] {
        run_in(&w, ctx_of(&w, Some(task)).await).await;
        assert_eq!(seen(&w, id), "the tool could not be run");
    }
    assert_eq!(w.jobs.warm_starts(), 0);
    assert!(w.jobs.pvc_names().is_empty());
    assert!(rows(&w, "tv_rs_a").await.is_empty() && rows(&w, "tv_rs_b").await.is_empty());
}

#[tokio::test]
async fn a_start_after_the_task_ended_creates_no_pvc_for_a_sandbox_with_volumes() {
    let w = world_with(script(&[("c1", "tv-ended")]), warm_settings()).await;
    task_box(&w, "tv-ended", "tv_ended", "/work").await;
    let task = running_task(&w).await;
    end_task(&w, task).await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c1"), "the task has ended");
    assert!(warm_rows(&w, "tv-ended").await.is_empty());
    assert!(rows(&w, "tv_ended").await.is_empty());
    assert!(w.jobs.pvc_names().is_empty());
    assert_eq!(w.jobs.warm_starts(), 0);
}

/// A user already at a warm cap that retries creates no volume row and no PVC for the refused start.
async fn over_cap_start_creates_no_volume(settings: SandboxWarm, name: &str, class: &str) {
    let w = world_with(
        script(&[("c1", name), ("c2", name), ("c3", name)]),
        settings,
    )
    .await;
    task_box(&w, name, class, "/work").await;
    let first = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(first)).await).await;
    assert_eq!(seen(&w, "c1"), "/bin/echo x");
    assert_eq!(rows(&w, class).await.len(), 1);
    let pvcs = w.jobs.pvc_names().len();
    for id in ["c2", "c3"] {
        let t = running_task(&w).await;
        run_in(&w, ctx_of(&w, Some(t)).await).await;
        assert_eq!(
            seen(&w, id),
            "too many warm sandboxes are running; try again later"
        );
    }
    assert_eq!(
        rows(&w, class).await.len(),
        1,
        "no volume row for a refused start"
    );
    assert_eq!(w.jobs.pvc_names().len(), pvcs, "no PVC for a refused start");
    assert_eq!(w.jobs.warm_starts(), 1);
}

#[tokio::test]
async fn a_task_start_over_the_task_cap_creates_no_volume() {
    let mut settings = warm_settings();
    settings.task_per_principal = 1;
    over_cap_start_creates_no_volume(settings, "tv-cap", "tv_cap").await;
}

#[tokio::test]
async fn a_task_start_over_the_total_cap_creates_no_volume() {
    let mut settings = warm_settings();
    settings.total = 1;
    over_cap_start_creates_no_volume(settings, "tv-total", "tv_total").await;
}

#[tokio::test]
async fn a_conversation_warm_sandbox_with_volumes_is_refused_and_creates_nothing() {
    let w = world_with(
        script(&[("c1", "tv-conv-task"), ("c2", "tv-conv-dep")]),
        warm_settings(),
    )
    .await;
    put_task_class(&w, "tv_cwt").await;
    let mut dep = task_class("tv_cwd");
    dep.scope = "deployment".into();
    dep.size_mib = None;
    dep.claim = Some("tv-cwd-data".into());
    vol::put_class(&w.pool, &dep).await.unwrap();
    // A hand-edited row: the admin route never stores a conversation-scoped warm sandbox with volumes.
    add_sandbox(
        &w,
        "tv-conv-task",
        conversation_warm(),
        vec![decl("tv_cwt", "/work")],
    )
    .await;
    add_sandbox(
        &w,
        "tv-conv-dep",
        conversation_warm(),
        vec![decl("tv_cwd", "/ref")],
    )
    .await;
    let task = running_task(&w).await;
    for id in ["c1", "c2"] {
        run_in(&w, ctx_of(&w, Some(task)).await).await;
        // `SandboxEntry::from_manifest` rejects the pair, so the tool is not even offered and dispatch is never reached; this pins the
        // fail-closed result only. The dispatch guard behind it (defence in depth) cannot be reached through an entry that cannot exist.
        assert_eq!(
            seen(&w, id),
            format!(
                "kubeclaw/sandbox_exec is not offered on this turn: {}",
                kubeclaw_coordinator::turn::sandbox::SANDBOX_NOT_IN_RUN
            ),
            "{id}"
        );
    }
    assert_eq!(w.jobs.warm_starts(), 0);
    assert!(w.jobs.pvc_names().is_empty());
    assert!(rows(&w, "tv_cwt").await.is_empty());
}

#[tokio::test]
async fn a_deployment_class_at_work_keeps_its_own_sentence_and_the_old_restart_note() {
    let w = world_with(
        script(&[("c1", "tv-depwork"), ("c2", "tv-depwork")]),
        warm_settings(),
    )
    .await;
    let mut dep = task_class("tv_depwork");
    dep.scope = "deployment".into();
    dep.size_mib = None;
    dep.claim = Some("tv-depwork-data".into());
    vol::put_class(&w.pool, &dep).await.unwrap();
    add_sandbox(
        &w,
        "tv-depwork",
        task_warm(),
        vec![decl("tv_depwork", "/work")],
    )
    .await;
    let task = running_task(&w).await;
    let (desc, _) = listing(&w, &ctx_of(&w, Some(task)).await, true, true)
        .await
        .unwrap();
    assert!(
        desc.contains("Processes do not persist between calls. /work is read-only shared data."),
        "{desc}"
    );
    assert!(!desc.contains("persist for this task"), "{desc}");
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c1"), "/bin/echo x");
    let spec = w.jobs.warm_pod_spec(&w.jobs.warm_pod_names()[0]).unwrap();
    assert!(spec.mounts[0].read_only && spec.mounts[0].volume_id.is_none());
    backdate(&w, "tv-depwork").await;
    sweep_once(&w.deps).await.unwrap();
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c2"), format!("{NOTE_GONE}\n/bin/echo x"));
}

#[tokio::test]
async fn a_start_refused_at_the_cap_takes_no_volume_of_the_refused_sandbox() {
    let settings = SandboxWarm {
        task_per_principal: 1,
        ..warm_settings()
    };
    let w = world_with(script(&[("c1", "tv-cap-a"), ("c2", "tv-cap-b")]), settings).await;
    task_box(&w, "tv-cap-a", "tv_cap_a", "/work").await;
    task_box(&w, "tv-cap-b", "tv_cap_b", "/work").await;
    let task = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(seen(&w, "c1"), "/bin/echo x");
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    assert_eq!(
        seen(&w, "c2"),
        "too many warm sandboxes are running; try again later"
    );
    // The cap is checked before any volume is taken: the refused sandbox gets no row and no PVC.
    assert!(rows(&w, "tv_cap_b").await.is_empty());
    assert!(warm_rows(&w, "tv-cap-b").await.is_empty());
    assert_eq!(w.jobs.pvc_names().len(), 1, "only the first sandbox's PVC");
    assert_eq!(w.jobs.warm_starts(), 1);
}

// ---------- the sweeps: task end, the hold backstop, the erase paths ----------

async fn audit_rows(w: &W) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit")
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn scope_rows(w: &W, task: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM warm_sandbox_scope WHERE task_id = $1")
        .bind(task)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

/// The same world's database and runner behind deps with the given switches (the sweeps read them from `TurnControl`).
fn deps_with(w: &W, warm: SandboxWarm, volumes_enabled: bool) -> Arc<TurnDeps> {
    let cap = FakeCapability::new(vec![], HashMap::<String, CallResult>::new());
    let mut d = rich_deps(w.pool.clone(), w.llm.clone(), Arc::new(cap), Arc::new(Sink));
    d.jobs = w.jobs.clone();
    d.turn_control = Arc::new(
        TurnControl::default()
            .with_sandbox_exec(true)
            .with_sandbox_warm(warm)
            .with_volumes(ManagedVolumes {
                enabled: volumes_enabled,
                caps: Caps {
                    per_principal: 10,
                    principal_mib: 1_000_000,
                    total: 100,
                },
            }),
    );
    Arc::new(d)
}

#[tokio::test]
async fn the_task_end_step_stops_reaps_and_releases() {
    let w = world_with(script(&[("c1", "te-one")]), warm_settings()).await;
    task_box(&w, "te-one", "te_one", "/work").await;
    let task = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let v = the_volume(&w, "te_one").await;
    assert_eq!(scope_rows(&w, task).await, 1);
    let audit = audit_rows(&w).await;
    let (stops, deleted) = (
        sandbox::warm_stops("te-one", "task_ended"),
        volume::deleted("te_one", "task_ended"),
    );

    end_task(&w, task).await;
    sweep_once(&w.deps).await.unwrap();
    assert!(warm_rows(&w, "te-one").await.is_empty(), "the row is gone");
    assert!(w.jobs.warm_pod_names().is_empty(), "the pod is gone");
    assert_eq!(sandbox::warm_stops("te-one", "task_ended"), stops + 1);
    assert_eq!(scope_rows(&w, task).await, 0, "the scope row is dropped");
    let held = vol::get_instance(&w.pool, v.id).await.unwrap().unwrap();
    assert_eq!((held.state.as_str(), held.holder_warm_id), ("ready", None));

    let report = volume_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(
        (report.task_ended, report.rows_deleted),
        (1, 1),
        "{report:?}"
    );
    assert!(rows(&w, "te_one").await.is_empty());
    assert!(w.jobs.pvc_names().is_empty(), "the PVC is deleted");
    assert_eq!(volume::deleted("te_one", "task_ended"), deleted + 1);
    assert_eq!(audit_rows(&w).await, audit, "no authz_audit row");
}

#[tokio::test]
async fn task_end_steps_run_with_warm_and_volumes_off_and_without_a_runner() {
    let w = world_with(script(&[("c1", "to-one")]), warm_settings()).await;
    task_box(&w, "to-one", "to_one", "/work").await;
    let task = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let v = the_volume(&w, "to_one").await;
    end_task(&w, task).await;

    let off = deps_with(
        &w,
        SandboxWarm {
            enabled: false,
            ..warm_settings()
        },
        false,
    );
    w.jobs.set_warm_available(false);
    w.jobs.set_volume_available(false);
    sweep_once(&off).await.unwrap();
    let r = warm_rows(&w, "to-one").await;
    assert_eq!(r.len(), 1, "not reaped without a runner: {r:?}");
    assert_eq!(
        (r[0].1.as_str(), r[0].3.as_deref()),
        ("stopping", Some("task_ended")),
        "the database step ran"
    );
    assert_eq!(
        scope_rows(&w, task).await,
        1,
        "a stopping row keeps its scope"
    );
    assert_eq!(w.jobs.warm_pod_names().len(), 1);
    volume_sweep::sweep_once(&off).await.unwrap();
    let held = vol::get_instance(&w.pool, v.id).await.unwrap().unwrap();
    assert_eq!(
        (held.state.as_str(), held.holder_warm_id.is_some()),
        ("busy", true),
        "the hold persists and nothing is erased early"
    );
    assert_eq!(w.jobs.pvc_names().len(), 1);

    w.jobs.set_warm_available(true);
    w.jobs.set_volume_available(true);
    sweep_once(&off).await.unwrap();
    assert!(warm_rows(&w, "to-one").await.is_empty());
    assert_eq!(scope_rows(&w, task).await, 0);
    assert_released(&w, v.id, "after the reap").await;
    volume_sweep::sweep_once(&off).await.unwrap();
    assert!(rows(&w, "to_one").await.is_empty());
    assert!(w.jobs.pvc_names().is_empty());
}

#[tokio::test]
async fn the_volume_task_end_step_is_database_only() {
    let w = world().await;
    put_task_class(&w, "dbonly").await;
    let task = running_task(&w).await;
    drop(
        prepare(
            &w,
            &ctx_of(&w, Some(task)).await,
            &[decl("dbonly", "/data")],
        )
        .await
        .map_err(|e| e.text)
        .unwrap()
        .unwrap(),
    );
    let v = the_volume(&w, "dbonly").await;
    wait_state(&w, v.id, "ready").await;
    end_task(&w, task).await;
    w.jobs.set_volume_available(false);
    let report = volume_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.task_ended, 1);
    let v = vol::get_instance(&w.pool, v.id).await.unwrap().unwrap();
    assert_eq!(v.stop_reason.as_deref(), Some("task_ended"));
    assert_eq!(v.state, "erasing", "marked erasing, PVC not touched");
    assert_eq!(w.jobs.pvc_names().len(), 1);
    w.jobs.set_volume_available(true);
    volume_sweep::sweep_once(&w.deps).await.unwrap();
    assert!(rows(&w, "dbonly").await.is_empty());
}

#[tokio::test]
async fn a_volume_in_use_when_its_task_ends_is_skipped_by_one_pass_and_erased_by_the_next() {
    let w = world().await;
    put_task_class(&w, "late").await;
    let task = running_task(&w).await;
    // A call holds the volume under its per-call lease when the task ends.
    let held = prepare(&w, &ctx_of(&w, Some(task)).await, &[decl("late", "/data")])
        .await
        .map_err(|e| e.text)
        .unwrap()
        .unwrap();
    let v = the_volume(&w, "late").await;
    assert_eq!(v.state, "busy");
    end_task(&w, task).await;
    let first = volume_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(first.task_ended, 0, "{first:?}");
    assert_eq!(the_volume(&w, "late").await.state, "busy", "still in use");
    assert_eq!(w.jobs.pvc_names().len(), 1);
    // The call ends and releases the volume.
    drop(held);
    wait_state(&w, v.id, "ready").await;
    let second = volume_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(
        (second.task_ended, second.rows_deleted),
        (1, 1),
        "{second:?}"
    );
    assert!(rows(&w, "late").await.is_empty());
    assert!(w.jobs.pvc_names().is_empty(), "the PVC is deleted");
}

#[tokio::test]
async fn a_retained_volume_is_erased_only_after_retain_seconds() {
    let w = world().await;
    let mut class = task_class("retained");
    class.retain_seconds = 3600;
    vol::put_class(&w.pool, &class).await.unwrap();
    let task = running_task(&w).await;
    drop(
        prepare(
            &w,
            &ctx_of(&w, Some(task)).await,
            &[decl("retained", "/data")],
        )
        .await
        .map_err(|e| e.text)
        .unwrap()
        .unwrap(),
    );
    let v = the_volume(&w, "retained").await;
    wait_state(&w, v.id, "ready").await;
    end_task(&w, task).await;
    let report = volume_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.task_ended, 0, "retained for an hour");
    assert_eq!(rows(&w, "retained").await.len(), 1);
    sqlx::query("UPDATE task SET ended_at = now() - interval '2 hours' WHERE id = $1")
        .bind(task)
        .execute(&w.pool)
        .await
        .unwrap();
    let report = volume_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(
        (report.task_ended, report.rows_deleted),
        (1, 1),
        "{report:?}"
    );
    assert!(rows(&w, "retained").await.is_empty());
}

#[tokio::test]
async fn an_in_flight_call_at_task_end_discards_its_output() {
    let w = world_with(script(&[("c1", "fl-one")]), warm_settings()).await;
    task_box(&w, "fl-one", "fl_one", "/work").await;
    let task = running_task(&w).await;
    let gate = Arc::new(Gate::new());
    w.jobs.set_warm_exec_gate(Some(gate.clone()));
    let run = spawn_run(&w, ctx_of(&w, Some(task)).await);
    tokio::time::timeout(HANG, async {
        while w.jobs.warm_execs() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    end_task(&w, task).await;
    sweep_once(&w.deps).await.unwrap();
    assert!(w.jobs.warm_pod_names().is_empty(), "the pod was deleted");
    gate.open();
    finish(run).await;
    assert_eq!(seen(&w, "c1"), "the sandbox connection failed");
    sweep_once(&w.deps).await.unwrap();
    assert!(
        warm_rows(&w, "fl-one").await.is_empty(),
        "no warm row is left"
    );
    assert_released_or_erased(&w, "fl_one").await;
}

/// The only volume of `class` is not held: it is `ready` (released) or already being erased.
async fn assert_released_or_erased(w: &W, class: &str) {
    let v = the_volume(w, class).await;
    assert!(
        matches!(v.state.as_str(), "ready" | "erasing"),
        "{:?}",
        v.state
    );
    assert_eq!(v.holder_warm_id, None, "the hold is released");
    assert_eq!(v.owner_instance, None, "no per-call lease");
}

#[tokio::test]
async fn the_hold_backstop_clears_a_hold_whose_warm_row_is_missing() {
    let w = world_with(script(&[("c1", "hb-one")]), warm_settings()).await;
    task_box(&w, "hb-one", "hb_one", "/work").await;
    let task = running_task(&w).await;
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let v = the_volume(&w, "hb_one").await;
    let id = warm_id_of(&w, "hb-one").await;
    let pod = warm_rows(&w, "hb-one").await[0].4.clone();
    sqlx::query("DELETE FROM warm_sandbox WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();

    // The row is gone but the pod is not: the hold stays while the pod mounts the volume.
    let report = volume_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.holds_cleared, 0, "a pod still mounts the volume");
    let held = vol::get_instance(&w.pool, v.id).await.unwrap().unwrap();
    assert_eq!(held.holder_warm_id, Some(id));

    w.jobs.warm_delete(&pod).await.unwrap();
    let started = std::time::Instant::now();
    let report = volume_sweep::sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.holds_cleared, 1, "{report:?}");
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "two zero answers"
    );
    assert_released(&w, v.id, "the backstop").await;
}

/// A background run in conversation `reference` scoped to `task`.
async fn bg_in(w: &W, task: Uuid, reference: &str) -> TurnContext {
    let mut ctx = ctx_of(w, Some(task)).await;
    let other = turn_ctx(&w.pool, w.alice, CHAN, reference).await;
    ctx.conversation = other.conversation;
    ctx.conversation_ref = other.conversation_ref;
    ctx
}

/// The only warm row of `sandbox` is `stopping` for `reason` and its volume is `erasing`; returns that row's pod name.
async fn assert_holder_marked(w: &W, sandbox: &str, v: &VolumeRow, reason: &str) -> String {
    let r = warm_rows(w, sandbox).await;
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(
        (r[0].1.as_str(), r[0].3.as_deref()),
        ("stopping", Some(reason))
    );
    let now = vol::get_instance(&w.pool, v.id).await.unwrap().unwrap();
    assert_eq!(now.state, "erasing");
    r[0].4.clone()
}

/// [`assert_holder_marked`], then the next warm sweep removes the pod and releases the hold (the volume stays `erasing`).
async fn assert_holder_stopped(w: &W, sandbox: &str, v: &VolumeRow, reason: &str) {
    assert_holder_marked(w, sandbox, v, reason).await;
    sweep_once(&w.deps).await.unwrap();
    assert!(warm_rows(w, sandbox).await.is_empty());
    let now = vol::get_instance(&w.pool, v.id).await.unwrap().unwrap();
    assert_eq!((now.state.as_str(), now.holder_warm_id), ("erasing", None));
}

/// One call BEFORE any sweep, while the erased volume's holder pod `old_pod` is still `stopping` (and still exists): the call must exec in
/// a different pod (a new one, generation + 1, or after an inline reap) and must not take the stopped row back.
async fn a_call_before_the_sweep_runs_in_a_new_pod(
    w: &W,
    sandbox: &str,
    old_pod: &str,
    ctx: TurnContext,
) {
    let before = w.jobs.warm_exec_log().len();
    run_in(w, ctx).await;
    let log = w.jobs.warm_exec_log();
    assert_eq!(log.len(), before + 1, "the call ran once: {log:?}");
    assert_ne!(log[before].0, old_pod, "the stopped pod was used");
    let r = warm_rows(w, sandbox).await;
    let old = r.iter().find(|x| x.4 == old_pod);
    assert!(
        old.is_none_or(|x| x.1 == "stopping"),
        "the stopped row was claimed again: {r:?}"
    );
    let new = r.iter().find(|x| x.4 != old_pod).expect("a new row");
    assert_eq!(new.2, 2, "a new pod, generation + 1: {r:?}");
}

#[tokio::test]
async fn erase_paths_stop_the_holder_pod() {
    let w = world_with(
        script(&[
            ("c1", "ep-class"),
            ("c2", "ep-class"),
            ("c3", "ep-one"),
            ("c4", "ep-one"),
            ("c5", "ep-conv"),
            ("c6", "ep-prin"),
        ]),
        warm_settings(),
    )
    .await;
    for (b, c) in [
        ("ep-class", "ep_class"),
        ("ep-one", "ep_one"),
        ("ep-conv", "ep_conv"),
        ("ep-prin", "ep_prin"),
    ] {
        task_box(&w, b, c, "/work").await;
    }
    let task = running_task(&w).await;
    let task2 = running_task_of(&w, w.alice, "c2").await;

    // A class erase.
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let v = the_volume(&w, "ep_class").await;
    assert_eq!(
        vol::mark_class_erasing(&w.pool, "ep_class", "operator")
            .await
            .unwrap()
            .len(),
        1
    );
    let old_pod = assert_holder_marked(&w, "ep-class", &v, "volume_erased").await;
    a_call_before_the_sweep_runs_in_a_new_pod(
        &w,
        "ep-class",
        &old_pod,
        ctx_of(&w, Some(task)).await,
    )
    .await;
    sweep_once(&w.deps).await.unwrap();
    assert_eq!(
        warm_rows(&w, "ep-class").await.len(),
        1,
        "only the new pod's row"
    );
    let all = rows(&w, "ep_class").await;
    assert_eq!(all.len(), 2, "a NEW volume: {all:?}");
    assert_eq!(all.iter().filter(|x| x.state == "erasing").count(), 1);

    // A single-volume erase.
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let v = the_volume(&w, "ep_one").await;
    assert!(vol::mark_erasing(&w.pool, v.id, "operator").await.unwrap());
    let old_pod = assert_holder_marked(&w, "ep-one", &v, "volume_erased").await;
    a_call_before_the_sweep_runs_in_a_new_pod(&w, "ep-one", &old_pod, ctx_of(&w, Some(task)).await)
        .await;
    sweep_once(&w.deps).await.unwrap();
    assert_eq!(
        warm_rows(&w, "ep-one").await.len(),
        1,
        "only the new pod's row"
    );
    assert_eq!(rows(&w, "ep_one").await.len(), 2, "a NEW volume");

    // A conversation erase (the store half of the erase transaction).
    run_in(&w, ctx_of(&w, Some(task)).await).await;
    let v = the_volume(&w, "ep_conv").await;
    let mut tx = w.pool.begin().await.unwrap();
    let conv = v.conversation_id.expect("a conversation");
    store::erase_conversation(&mut tx, conv).await.unwrap();
    vol::erase_conversation(&mut tx, conv).await.unwrap();
    tx.commit().await.unwrap();
    assert_holder_stopped(&w, "ep-conv", &v, "erased").await;

    // A principal erase, on a second conversation so the rows above are not what it finds.
    run_in(&w, bg_in(&w, task2, "c2").await).await;
    let v = the_volume(&w, "ep_prin").await;
    let mut tx = w.pool.begin().await.unwrap();
    store::erase_principal(&mut tx, w.alice.0).await.unwrap();
    vol::erase_principal(&mut tx, w.alice.0).await.unwrap();
    tx.commit().await.unwrap();
    assert_holder_stopped(&w, "ep-prin", &v, "erased").await;
}
