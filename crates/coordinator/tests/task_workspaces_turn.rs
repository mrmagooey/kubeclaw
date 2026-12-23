//! Task-scoped sandboxes and volumes in the turn loop (docs/specs/2026-12-23-v2-task-workspaces.md TW4, TW12, TW22, TW26): the listing,
//! the refusals outside a background run, and per-call task volumes. Real Postgres, the Fake runner's PVCs.
//!
//! The metric counters are process-global: every test names its classes and sandboxes uniquely.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{grant_both, insert_channel, insert_user, rich_deps, turn_ctx};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::jobs::{FakeJobRunner, ToolInvocation};
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::turn::control::{ManagedVolumes, SandboxWarm, TurnControl};
use kubeclaw_coordinator::turn::sandbox::{self, SandboxOffer, SANDBOX_EXEC_TOOL};
use kubeclaw_coordinator::turn::tools::visible_registry_tools_among;
use kubeclaw_coordinator::turn::{volume, OutboundRich, TurnContext, TurnKind};
use kubeclaw_coordinator::{FakeCapability, OutboundSink, RouteOutcome, TurnDeps};
use kubeclaw_store::sandbox::SandboxManifest;
use kubeclaw_store::volume::{self as vol, Caps, VolumeClass, VolumeDecl, VolumeRow};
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
}

async fn world() -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    let jobs = Arc::new(FakeJobRunner::new(HashMap::new()));
    let llm = Arc::new(FakeLlm::scripted(vec![]));
    let cap = FakeCapability::new(vec![], HashMap::<String, CallResult>::new());
    let mut d = rich_deps(pool.clone(), llm, Arc::new(cap), Arc::new(Sink));
    d.jobs = jobs.clone();
    d.turn_control = Arc::new(
        TurnControl::default()
            .with_sandbox_exec(true)
            .with_sandbox_warm(SandboxWarm {
                enabled: true,
                max_seconds: 3600,
                per_principal: 5,
                total: 50,
                task_max_seconds: 86400,
                task_per_principal: 4,
            })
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
        },
    )
    .await
    .unwrap();
    grant_both(&w.pool, &w.alice, CHAN, &format!("sandbox:{name}")).await;
    for d in &volumes {
        grant_both(&w.pool, &w.alice, CHAN, &format!("volume:{}", d.class)).await;
    }
}

fn task_warm() -> Option<Value> {
    Some(json!({"idle_seconds": 900, "max_seconds": 3600, "scope": "task"}))
}

/// A registry tool declaring `volumes`, granted to alice and the channel together with every declared class.
async fn add_tool(w: &W, name: &str, volumes: &[VolumeDecl]) {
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
    for d in volumes {
        grant_both(&w.pool, &w.alice, CHAN, &format!("volume:{}", d.class)).await;
    }
}

/// A running task of alice on conversation `c1`; the conversation's id is returned with it.
async fn running_task(w: &W) -> Uuid {
    let conv = turn_ctx(&w.pool, w.alice, CHAN, "c1").await.conversation.0;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
         conversation_id, origin_turn_id, description, deadline_at) \
         VALUES ($1, 'capability', 'echo', $2, $2, $3, $4, 'c1', $5, 't0', 'a task', now() + interval '2 hours')",
    )
    .bind(id)
    .bind(format!("ext-{id}"))
    .bind(w.alice.0)
    .bind(CHAN)
    .bind(conv)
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
            user_present: false,
            depth: 0,
            nest: false,
            scope_task,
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
            approval_reachable: reachable,
            jobs: w.jobs.as_ref(),
            volumes: volume::available(&w.deps),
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
