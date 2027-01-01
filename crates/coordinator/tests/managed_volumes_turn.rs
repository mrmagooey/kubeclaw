//! Managed volumes in the turn loop (docs/specs/2026-11-26-v2-managed-volumes.md V2, V4-V7, V9-V11, V13-V15): availability, `volume:<class>`
//! authorization, first use and reuse, scopes, the lease and its release barrier, caps, erase, the sweep and the metrics. Real `run_turn`,
//! real Postgres, the Fake runner's PVCs.
//!
//! The metric counters are process-global: every test names its classes uniquely.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{
    done, grant_both, grant_role, insert_channel, insert_user, result_block, result_text,
    rich_deps, turn_ctx,
};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::fake::FakePvc;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult, JobRunner, VolumeMount};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::volume_sweep::sweep_once;
use kubeclaw_coordinator::turn::control::{
    Admission, Entered, ManagedVolumes, Owner, SlotKey, TurnControl,
};
use kubeclaw_coordinator::turn::sandbox::SANDBOX_EXEC_TOOL;
use kubeclaw_coordinator::turn::volume;
use kubeclaw_coordinator::turn::{OutboundRich, TurnKind};
use kubeclaw_coordinator::{run_turn, FakeCapability, OutboundSink, RouteOutcome, TurnDeps};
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

struct Opts {
    enabled: bool,
    caps: Caps,
    lease: Option<Duration>,
    barrier: Option<Duration>,
    /// Tools whose Fake run stays in flight this long.
    holds: Vec<(&'static str, Duration)>,
    tools: Vec<&'static str>,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            enabled: true,
            caps: Caps {
                per_principal: 10,
                principal_mib: 1_000_000,
                total: 100,
            },
            lease: None,
            barrier: None,
            holds: vec![],
            tools: vec![],
        }
    }
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    bob: PrincipalId,
    llm: Arc<FakeLlm>,
    jobs: Arc<FakeJobRunner>,
    deps: Arc<TurnDeps>,
}

/// `tools` are the canned plain/registry tool names (and `sandbox-<name>` for sandboxes); each answers `ok`.
async fn world(script: Vec<Vec<StreamEvent>>, opts: Opts) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    let bob = insert_user(&pool, "bob").await;
    insert_channel(&pool, CHAN).await;
    let mut canned = HashMap::new();
    for t in &opts.tools {
        canned.insert(
            (*t).to_string(),
            JobResult::Ok(json!({"content": [{"type": "text", "text": "ok"}], "isError": false})),
        );
    }
    let mut jobs = FakeJobRunner::new(canned);
    for (tool, hold) in &opts.holds {
        jobs = jobs.with_hold(tool, *hold);
    }
    let jobs = Arc::new(jobs);
    let llm = Arc::new(FakeLlm::scripted(script));
    let cap = FakeCapability::new(vec![], HashMap::<String, CallResult>::new());
    let mut d = rich_deps(pool.clone(), llm.clone(), Arc::new(cap), Arc::new(Sink));
    d.jobs = jobs.clone();
    let mut control = TurnControl::default()
        .with_sandbox_exec(true)
        .with_volumes(ManagedVolumes {
            enabled: opts.enabled,
            caps: opts.caps,
        });
    if let Some(b) = opts.barrier {
        control = control.with_volume_barrier_timeout(b);
    }
    d.turn_control = Arc::new(control);
    if let Some(lease) = opts.lease {
        d.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
            agent_run_lease: lease,
            ..Default::default()
        }));
    }
    W {
        pool,
        _g: g,
        alice,
        bob,
        llm,
        jobs,
        deps: Arc::new(d),
    }
}

fn call_turn(id: &str, name: &str, args: Value) -> Vec<StreamEvent> {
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

/// One tool call turn and the closing text turn.
fn one_call(id: &str, tool: &str) -> Vec<Vec<StreamEvent>> {
    vec![call_turn(id, tool, json!({})), done()]
}

fn native(p: PrincipalId, w: &W) -> String {
    if p == w.alice {
        "alice-native".into()
    } else {
        "bob-native".into()
    }
}

async fn run_as(w: &W, p: PrincipalId, conv: &str) {
    let mut ctx = turn_ctx(&w.pool, p, CHAN, conv).await;
    ctx.kind = TurnKind::Inbound;
    ctx.native_identity = Some(native(p, w));
    run_turn(&w.deps, ctx, Some("go".into()), Vec::new())
        .await
        .expect("run_turn");
}

async fn run(w: &W, conv: &str) {
    run_as(w, w.alice, conv).await;
}

struct Running {
    handle: tokio::task::JoinHandle<anyhow::Result<RouteOutcome>>,
}

async fn spawn_turn(w: &W, conv: &str) -> Running {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.native_identity = Some(native(w.alice, w));
    let turn_id = ctx.turn_id.0.clone();
    let slot = match w.deps.turn_control.enter(
        SlotKey::new(CHAN, conv),
        Admission {
            turn_id,
            owner: Owner::new(w.alice, "alice-native"),
            idempotency_key: None,
        },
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
    tokio::time::timeout(HANG, r.handle)
        .await
        .expect("turn hung")
        .unwrap()
        .expect("run_turn");
}

fn seen(w: &W, id: &str) -> (String, bool) {
    let req = w.llm.requests().last().unwrap().clone();
    (
        result_text(&req, id),
        result_block(&req, id)["is_error"]
            .as_bool()
            .unwrap_or(false),
    )
}

fn offered(w: &W, tool: &str) -> bool {
    w.llm
        .requests()
        .first()
        .unwrap()
        .tools
        .iter()
        .any(|t| t.name == tool)
}

fn class(name: &str, scope: &str) -> VolumeClass {
    VolumeClass {
        name: name.into(),
        scope: scope.into(),
        size_mib: (scope != "deployment").then_some(128),
        storage_class: None,
        idle_days: (scope != "deployment").then_some(30),
        claim: None,
        description: String::new(),
        retain_seconds: 0,
    }
}

async fn put_class(w: &W, name: &str, scope: &str) {
    vol::put_class(&w.pool, &class(name, scope)).await.unwrap();
}

async fn put_deployment(w: &W, name: &str, claim: &str) {
    let mut c = class(name, "deployment");
    c.claim = Some(claim.into());
    vol::put_class(&w.pool, &c).await.unwrap();
}

fn decl(class: &str, path: &str) -> Value {
    json!({"class": class, "path": path})
}

/// A registry tool declaring `volumes`, granted to alice and the channel; `grant_volumes` also grants every declared class.
async fn add_tool(w: &W, name: &str, volumes: Value, timeout: i32, grant_volumes: bool) {
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, volumes) \
         VALUES ($1, $2, 'a tool', '{}'::jsonb, '{}', '{}'::jsonb, $3, false, $4)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(timeout)
    .bind(&volumes)
    .execute(&w.pool)
    .await
    .unwrap();
    grant_both(&w.pool, &w.alice, CHAN, &format!("tool:{name}")).await;
    grant_both(&w.pool, &w.bob, CHAN, &format!("tool:{name}")).await;
    if grant_volumes {
        for d in volumes.as_array().unwrap() {
            let res = format!("volume:{}", d["class"].as_str().unwrap());
            grant_both(&w.pool, &w.alice, CHAN, &res).await;
            grant_both(&w.pool, &w.bob, CHAN, &res).await;
        }
    }
}

async fn add_sandbox(w: &W, name: &str, volumes: Vec<VolumeDecl>) {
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
            warm: None,
            run_as: None,
            volumes: volumes.clone(),
            export: true,
        },
    )
    .await
    .unwrap();
    grant_both(&w.pool, &w.alice, CHAN, &format!("sandbox:{name}")).await;
    for d in &volumes {
        grant_both(&w.pool, &w.alice, CHAN, &format!("volume:{}", d.class)).await;
    }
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

async fn poll<F: std::future::Future<Output = bool>>(what: &str, mut f: impl FnMut() -> F) {
    tokio::time::timeout(HANG, async {
        while !f().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

async fn wait_jobs(w: &W, n: usize) {
    tokio::time::timeout(HANG, async {
        while w.jobs.volume_jobs().len() < n {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the Job never started");
}

/// A `ready`, provisioned row, as a first call leaves it.
async fn seed_row(w: &W, class: &str, principal: PrincipalId, conv: Option<Uuid>) -> VolumeRow {
    let me = Uuid::new_v4();
    let row = vol::create_instance(
        &w.pool,
        Uuid::new_v4(),
        class,
        principal.0,
        conv,
        None,
        w.deps.turn_control.volume_caps(),
        me,
        Duration::from_secs(60),
    )
    .await
    .unwrap();
    assert!(vol::mark_provisioned(&w.pool, row.id, me).await.unwrap());
    assert!(vol::release(&w.pool, row.id, me).await.unwrap());
    vol::get_instance(&w.pool, row.id).await.unwrap().unwrap()
}

async fn conv_id(w: &W, conv: &str) -> Uuid {
    turn_ctx(&w.pool, w.alice, CHAN, conv).await.conversation.0
}

fn vid(n: u64) -> Uuid {
    Uuid::from_u128(u128::from(n) << 80)
}

fn pvc(id: Uuid, age_minutes: i64, owned: bool) -> FakePvc {
    FakePvc {
        labels: [
            (
                kubeclaw_coordinator::jobs::VOLUME_LABEL.to_string(),
                "true".to_string(),
            ),
            (
                kubeclaw_coordinator::jobs::VOLUME_ID_LABEL.to_string(),
                id.to_string(),
            ),
        ]
        .into(),
        access_modes: vec!["ReadWriteOnce".into()],
        created: chrono::Utc::now() - chrono::Duration::minutes(age_minutes),
        owned,
        deleting: false,
        size: Some("512Mi".into()),
    }
}

// ---------- first use, reuse, scopes ----------

#[tokio::test]
async fn the_first_call_creates_the_row_and_the_pvc_and_mounts_it_and_the_second_call_reuses_it() {
    let mut script = one_call("t1", "vt_first");
    script.extend(one_call("t2", "vt_first"));
    let w = world(
        script,
        Opts {
            tools: vec!["vt_first"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_first", "principal").await;
    add_tool(&w, "vt_first", json!([decl("v_first", "/data")]), 30, true).await;

    run(&w, "c1").await;
    assert_eq!(seen(&w, "t1"), ("ok".to_string(), false));
    let r = rows(&w, "v_first").await;
    assert_eq!(r.len(), 1);
    let row = r[0].clone();
    assert!(row.provisioned_at.is_some(), "the PVC was confirmed");
    assert_eq!(row.conversation_id, None);
    assert_eq!(row.principal, w.alice.0);
    wait_state(&w, row.id, "ready").await;
    assert_eq!(w.jobs.volume_creates(), 1);
    assert_eq!(w.jobs.pvc_names(), [row.pvc_name.clone()]);
    let jobs = w.jobs.volume_jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        jobs[0].mounts,
        [VolumeMount {
            claim: row.pvc_name.clone(),
            path: "/data".into(),
            read_only: false,
            volume_id: Some(row.id)
        }]
    );
    assert!(
        jobs[0].job_name.is_some(),
        "a fresh job id names the Job for the barrier"
    );
    assert_eq!(
        jobs[0].pod_labels["kubeclaw.io/volume-id-0"],
        row.id.to_string()
    );
    assert_eq!(volume::created("v_first"), 1);

    // The barrier ran against that Job before the lease was released.
    assert_eq!(
        w.jobs.volume_barriers(),
        [(jobs[0].job_name.clone().unwrap(), vec![row.id])]
    );

    // A second conversation of the same principal reuses the row and the PVC.
    run(&w, "c2").await;
    assert_eq!(seen(&w, "t2"), ("ok".to_string(), false));
    assert_eq!(rows(&w, "v_first").await.len(), 1);
    assert_eq!(w.jobs.volume_creates(), 1);
    let jobs = w.jobs.volume_jobs();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].mounts, jobs[0].mounts);
    assert_ne!(
        jobs[0].job_name, jobs[1].job_name,
        "every call has a fresh Job id"
    );
    assert_eq!(volume::created("v_first"), 1);
}

#[tokio::test]
async fn another_principal_gets_a_volume_of_their_own() {
    let mut script = one_call("t1", "vt_two");
    script.extend(one_call("t2", "vt_two"));
    let w = world(
        script,
        Opts {
            tools: vec!["vt_two"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_two", "principal").await;
    add_tool(&w, "vt_two", json!([decl("v_two", "/data")]), 30, true).await;
    run_as(&w, w.alice, "c1").await;
    run_as(&w, w.bob, "c1").await;
    assert_eq!(seen(&w, "t2"), ("ok".to_string(), false));
    let r = rows(&w, "v_two").await;
    assert_eq!(r.len(), 2);
    assert_ne!(r[0].pvc_name, r[1].pvc_name);
    let mut owners: Vec<Uuid> = r.iter().map(|x| x.principal).collect();
    owners.sort();
    let mut want = vec![w.alice.0, w.bob.0];
    want.sort();
    assert_eq!(owners, want);
    let jobs = w.jobs.volume_jobs();
    assert_ne!(jobs[0].mounts[0].claim, jobs[1].mounts[0].claim);
}

#[tokio::test]
async fn a_conversation_scoped_volume_is_one_per_conversation() {
    let mut script = one_call("t1", "vt_conv");
    script.extend(one_call("t2", "vt_conv"));
    script.extend(one_call("t3", "vt_conv"));
    let w = world(
        script,
        Opts {
            tools: vec!["vt_conv"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_conv", "conversation").await;
    add_tool(&w, "vt_conv", json!([decl("v_conv", "/notes")]), 30, true).await;
    run(&w, "c1").await;
    run(&w, "c2").await;
    run(&w, "c1").await;
    assert_eq!(seen(&w, "t3"), ("ok".to_string(), false));
    let r = rows(&w, "v_conv").await;
    assert_eq!(r.len(), 2, "c1 reused, c2 its own");
    let mut got: Vec<Option<Uuid>> = r.iter().map(|x| x.conversation_id).collect();
    got.sort();
    let mut want = vec![Some(conv_id(&w, "c1").await), Some(conv_id(&w, "c2").await)];
    want.sort();
    assert_eq!(got, want);
    assert_eq!(w.jobs.volume_creates(), 2);
}

#[tokio::test]
async fn a_conversation_scoped_volume_without_a_conversation_is_refused() {
    let w = world(vec![done()], Opts::default()).await;
    put_class(&w, "v_noconv", "conversation").await;
    put_class(&w, "v_pr_noconv", "principal").await;
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    ctx.conversation = kubeclaw_coordinator::ids::ConversationId(Uuid::nil());
    let decls = vec![VolumeDecl {
        class: "v_noconv".into(),
        path: "/n".into(),
        read_only: None,
    }];
    let mut inv = kubeclaw_coordinator::jobs::ToolInvocation {
        tool: "t".into(),
        arguments: Value::Null,
        turn_id: "t".into(),
        workspace: "/w".into(),
        exec_spec: None,
        mounts: vec![],
        job_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
        egress_admitted: None,
    };
    let err =
        match volume::prepare(&w.deps, &ctx, &decls, "t", &mut inv, Duration::from_secs(5)).await {
            Err(e) => e,
            Ok(_) => panic!("refused"),
        };
    assert_eq!(err.text, "the volume 'v_noconv' needs a conversation");
    assert!(rows(&w, "v_noconv").await.is_empty());
    // A principal-scoped class needs none.
    let decls = vec![VolumeDecl {
        class: "v_pr_noconv".into(),
        path: "/n".into(),
        read_only: None,
    }];
    assert!(
        volume::prepare(&w.deps, &ctx, &decls, "t", &mut inv, Duration::from_secs(5))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn an_agent_run_context_uses_its_own_principal() {
    let w = world(
        one_call("t1", "vt_agent"),
        Opts {
            tools: vec!["vt_agent"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_agent", "principal").await;
    add_tool(&w, "vt_agent", json!([decl("v_agent", "/data")]), 30, true).await;
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    ctx.kind = TurnKind::AgentRun {
        run: Uuid::new_v4(),
        user_present: true,
        depth: 1,
        nest: false,
        scope_task: None,
        budget_root: None,
    };
    // The run's context carries its owner as the principal; the volume is keyed by it, never by a run id.
    let decls = vec![VolumeDecl {
        class: "v_agent".into(),
        path: "/d".into(),
        read_only: None,
    }];
    let mut inv = kubeclaw_coordinator::jobs::ToolInvocation {
        tool: "t".into(),
        arguments: Value::Null,
        turn_id: ctx.turn_id.0.clone(),
        workspace: "/w".into(),
        exec_spec: None,
        mounts: vec![],
        job_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
        egress_admitted: None,
    };
    let held = volume::prepare(&w.deps, &ctx, &decls, "t", &mut inv, Duration::from_secs(5))
        .await
        .map_err(|e| e.text)
        .unwrap();
    assert!(held.is_some());
    let r = rows(&w, "v_agent").await;
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].principal, w.alice.0);
    drop(held);
    wait_state(&w, r[0].id, "ready").await;
}

// ---------- availability and authorization ----------

#[tokio::test]
async fn a_missing_volume_grant_hides_the_tool_and_refuses_the_call() {
    let w = world(
        vec![call_turn("t1", "vt_nogrant", json!({})), done()],
        Opts {
            tools: vec!["vt_nogrant", "vt_plain"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_nogrant", "principal").await;
    add_tool(
        &w,
        "vt_nogrant",
        json!([decl("v_nogrant", "/data")]),
        30,
        false,
    )
    .await;
    add_tool(&w, "vt_plain", json!([]), 30, false).await;
    run(&w, "c1").await;
    assert!(
        !offered(&w, "vt_nogrant"),
        "not offered without the volume grant"
    );
    assert!(
        offered(&w, "vt_plain"),
        "a tool without volumes is unaffected"
    );
    let (text, err) = seen(&w, "t1");
    assert!(err && text.contains("unknown tool"), "{text}");
    assert!(w.jobs.volume_jobs().is_empty());
    assert!(rows(&w, "v_nogrant").await.is_empty());

    // At call time too (the grant can change between the listing and the call).
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let decls = vec![VolumeDecl {
        class: "v_nogrant".into(),
        path: "/data".into(),
        read_only: None,
    }];
    let refusal = volume::check_call(&w.deps, &ctx, &decls, None)
        .await
        .unwrap()
        .expect("refused");
    assert_eq!(
        refusal.code,
        kubeclaw_coordinator::turn::failure::FailureCode::NotPermitted
    );
    assert!(refusal.text.contains("v_nogrant"));
    grant_both(&w.pool, &w.alice, CHAN, "volume:v_nogrant").await;
    assert!(volume::check_call(&w.deps, &ctx, &decls, None)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn the_channel_ceiling_applies_to_the_volume_grant() {
    let w = world(
        vec![done()],
        Opts {
            tools: vec!["vt_ceil"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_ceil", "principal").await;
    add_tool(&w, "vt_ceil", json!([decl("v_ceil", "/data")]), 30, false).await;
    // The user holds the volume grant; the channel's ceiling does not.
    grant_role(
        &w.pool,
        "user",
        &w.alice.0.to_string(),
        "invoke",
        "volume:v_ceil",
    )
    .await;
    run(&w, "c1").await;
    assert!(!offered(&w, "vt_ceil"));
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let decls = vec![VolumeDecl {
        class: "v_ceil".into(),
        path: "/data".into(),
        read_only: None,
    }];
    assert!(volume::check_call(&w.deps, &ctx, &decls, None)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn tool_and_sandbox_wildcards_never_match_a_volume_resource() {
    let w = world(vec![done()], Opts::default()).await;
    for res in ["tool:*", "sandbox:*", "capability:*"] {
        grant_both(&w.pool, &w.alice, CHAN, res).await;
    }
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    assert!(!kubeclaw_coordinator::turn::tools::authorize_volume(
        w.deps.policy.as_ref(),
        &ctx,
        "v_wild",
        None
    )
    .await
    .unwrap());
    grant_both(&w.pool, &w.alice, CHAN, "volume:v_wild").await;
    assert!(kubeclaw_coordinator::turn::tools::authorize_volume(
        w.deps.policy.as_ref(),
        &ctx,
        "v_wild",
        None
    )
    .await
    .unwrap());
    assert!(!kubeclaw_coordinator::turn::tools::authorize_volume(
        w.deps.policy.as_ref(),
        &ctx,
        "v_other",
        None
    )
    .await
    .unwrap());
}

#[tokio::test]
async fn with_the_switch_off_or_the_runner_unavailable_volume_tools_are_not_offered_or_run() {
    // Switch off.
    let w = world(
        vec![done()],
        Opts {
            enabled: false,
            tools: vec!["vt_off", "vt_plain2"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_off", "principal").await;
    add_tool(&w, "vt_off", json!([decl("v_off", "/data")]), 30, true).await;
    add_tool(&w, "vt_plain2", json!([]), 30, false).await;
    run(&w, "c1").await;
    assert!(!offered(&w, "vt_off"));
    assert!(offered(&w, "vt_plain2"));
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let decls = vec![VolumeDecl {
        class: "v_off".into(),
        path: "/data".into(),
        read_only: None,
    }];
    let refusal = volume::check_call(&w.deps, &ctx, &decls, None)
        .await
        .unwrap()
        .expect("refused");
    assert_eq!(
        refusal.text,
        "managed volumes are not enabled on this install"
    );

    // Switch on, runner unavailable.
    let w = world(
        vec![done()],
        Opts {
            tools: vec!["vt_unav"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_unav", "principal").await;
    add_tool(&w, "vt_unav", json!([decl("v_unav", "/data")]), 30, true).await;
    w.jobs.set_volume_available(false);
    run(&w, "c1").await;
    assert!(!offered(&w, "vt_unav"));
}

#[tokio::test]
async fn a_volume_that_becomes_unavailable_after_the_listing_refuses_the_call() {
    let w = world(
        vec![
            call_turn(
                "t1",
                SANDBOX_EXEC_TOOL,
                json!({"sandbox": "box_unav", "argv": ["/bin/echo", "hi"]}),
            ),
            done(),
        ],
        Opts {
            tools: vec!["sandbox-box_unav"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_unav2", "principal").await;
    add_sandbox(
        &w,
        "box_unav",
        vec![VolumeDecl {
            class: "v_unav2".into(),
            path: "/work".into(),
            read_only: None,
        }],
    )
    .await;
    // Call 1 of the readiness check is the listing's, call 2 the admission's: the runner loses its rights between them.
    let jobs = w.jobs.clone();
    w.jobs.set_sandbox_ready_hook(Some(Arc::new(move |n| {
        let jobs = jobs.clone();
        Box::pin(async move {
            if n == 2 {
                jobs.set_volume_available(false);
            }
        })
    })));
    run(&w, "c1").await;
    assert!(offered(&w, SANDBOX_EXEC_TOOL));
    let (text, err) = seen(&w, "t1");
    assert!(
        err && text == "managed volumes are not enabled on this install",
        "{text}"
    );
    assert!(w.jobs.volume_jobs().is_empty());
    assert!(rows(&w, "v_unav2").await.is_empty());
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
async fn a_volume_grant_revoked_after_the_listing_refuses_the_call_as_policy() {
    let w = world(
        vec![
            call_turn(
                "t1",
                SANDBOX_EXEC_TOOL,
                json!({"sandbox": "box_revoked", "argv": ["/bin/echo", "hi"]}),
            ),
            done(),
        ],
        Opts {
            tools: vec!["sandbox-box_revoked"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_revoked", "principal").await;
    add_sandbox(
        &w,
        "box_revoked",
        vec![VolumeDecl {
            class: "v_revoked".into(),
            path: "/work".into(),
            read_only: None,
        }],
    )
    .await;
    grant_both(&w.pool, &w.alice, CHAN, "volume:v_revoked").await;
    // Call 1 of the readiness check is the listing's, which comes after the grant check: the grant is revoked then, before the call.
    let pool = w.pool.clone();
    w.jobs.set_sandbox_ready_hook(Some(Arc::new(move |n| {
        let pool = pool.clone();
        Box::pin(async move {
            if n == 1 {
                sqlx::query("DELETE FROM role_permission WHERE resource = 'volume:v_revoked'")
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        })
    })));
    run(&w, "c1").await;
    assert!(offered(&w, SANDBOX_EXEC_TOOL));
    let (text, err) = seen(&w, "t1");
    assert!(err && text.contains("v_revoked"), "{text}");
    assert_eq!(
        refused_by_of(&w.deps, w.alice, "t1"),
        Some(kubeclaw_coordinator::activity::RefusedBy::Policy)
    );
    assert!(w.jobs.volume_jobs().is_empty());
}

// ---------- the lease ----------

#[tokio::test]
async fn a_busy_volume_is_waited_for_and_a_call_that_finds_it_free_in_time_succeeds() {
    let w = world(
        one_call("t1", "vt_wait"),
        Opts {
            tools: vec!["vt_wait"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_wait", "principal").await;
    add_tool(&w, "vt_wait", json!([decl("v_wait", "/data")]), 30, true).await;
    let row = seed_row(&w, "v_wait", w.alice, None).await;
    let other = Uuid::new_v4();
    assert!(matches!(
        vol::acquire(&w.pool, row.id, other, Duration::from_secs(60))
            .await
            .unwrap(),
        vol::Acquire::Acquired(_)
    ));
    let r = spawn_turn(&w, "c1").await;
    // The call's volume authorization (just before its dispatch) is audited; give it a moment to reach the wait, then it is still waiting.
    poll("the call to reach its dispatch", || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM authz_audit WHERE resource = 'volume:v_wait'",
        )
        .fetch_one(&w.pool)
        .await
        .unwrap()
            > 0
    })
    .await;
    assert!(w.jobs.volume_jobs().is_empty(), "the call is waiting");
    assert!(vol::release(&w.pool, row.id, other).await.unwrap());
    finish(r).await;
    assert_eq!(seen(&w, "t1"), ("ok".to_string(), false));
    assert_eq!(volume::busy("v_wait"), 0);
    assert_eq!(
        w.jobs.volume_creates(),
        0,
        "the seeded row is reused: no new PVC"
    );
}

#[tokio::test]
async fn a_volume_that_stays_busy_refuses_the_call_after_the_wait() {
    let w = world(
        one_call("t1", "vt_busy"),
        Opts {
            tools: vec!["vt_busy"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_busy", "principal").await;
    // The call's own timeout (1 s) bounds the wait.
    add_tool(&w, "vt_busy", json!([decl("v_busy", "/data")]), 1, true).await;
    let row = seed_row(&w, "v_busy", w.alice, None).await;
    let other = Uuid::new_v4();
    assert!(matches!(
        vol::acquire(&w.pool, row.id, other, Duration::from_secs(60))
            .await
            .unwrap(),
        vol::Acquire::Acquired(_)
    ));
    let started = std::time::Instant::now();
    run(&w, "c1").await;
    assert!(started.elapsed() < Duration::from_secs(10));
    let (text, err) = seen(&w, "t1");
    assert!(
        err && text == "the volume 'v_busy' is busy; try again",
        "{text}"
    );
    assert!(w.jobs.volume_jobs().is_empty(), "no Job was created");
    assert_eq!(volume::busy("v_busy"), 1);
    // The holder still holds it.
    assert_eq!(
        vol::get_instance(&w.pool, row.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "busy"
    );
}

#[tokio::test]
async fn an_erasing_volume_is_never_mounted_and_the_call_gets_a_fresh_one() {
    let w = world(
        one_call("t1", "vt_erasing"),
        Opts {
            tools: vec!["vt_erasing"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_erasing", "principal").await;
    add_tool(
        &w,
        "vt_erasing",
        json!([decl("v_erasing", "/data")]),
        30,
        true,
    )
    .await;
    let row = seed_row(&w, "v_erasing", w.alice, None).await;
    // A row that is erasing is not "the scope's volume": the call creates a fresh one.
    assert!(vol::mark_erasing(&w.pool, row.id, "operator")
        .await
        .unwrap());
    run(&w, "c1").await;
    assert_eq!(seen(&w, "t1"), ("ok".to_string(), false));
    let r = rows(&w, "v_erasing").await;
    assert_eq!(r.len(), 2);
    let fresh = r.iter().find(|x| x.state != "erasing").unwrap();
    assert_ne!(fresh.id, row.id);
    assert_eq!(w.jobs.volume_jobs()[0].mounts[0].claim, fresh.pvc_name);
}

#[tokio::test]
async fn the_caps_refuse_a_new_volume_and_the_volumes_already_taken_are_released() {
    let w = world(
        one_call("t1", "vt_cap"),
        Opts {
            tools: vec!["vt_cap"],
            caps: Caps {
                per_principal: 1,
                principal_mib: 1_000_000,
                total: 100,
            },
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_cap_a", "principal").await;
    put_class(&w, "v_cap_b", "principal").await;
    add_tool(
        &w,
        "vt_cap",
        json!([decl("v_cap_a", "/a"), decl("v_cap_b", "/b")]),
        30,
        true,
    )
    .await;
    run(&w, "c1").await;
    let (text, err) = seen(&w, "t1");
    assert!(
        err && text == "your storage quota is full: too many volumes",
        "{text}"
    );
    assert!(w.jobs.volume_jobs().is_empty());
    let a = rows(&w, "v_cap_a").await;
    assert_eq!(a.len(), 1, "the first volume was created");
    assert!(rows(&w, "v_cap_b").await.is_empty());
    wait_state(&w, a[0].id, "ready").await;
}

#[tokio::test]
async fn a_failed_pvc_create_abandons_the_row_and_the_sweep_drops_it() {
    let w = world(
        one_call("t1", "vt_cfail"),
        Opts {
            tools: vec!["vt_cfail"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_cfail", "principal").await;
    add_tool(&w, "vt_cfail", json!([decl("v_cfail", "/data")]), 30, true).await;
    w.jobs.set_volume_create_fails(true);
    run(&w, "c1").await;
    let (text, err) = seen(&w, "t1");
    assert!(
        err && text == "the volume 'v_cfail' could not be created",
        "{text}"
    );
    assert!(w.jobs.volume_jobs().is_empty());
    let r = rows(&w, "v_cfail").await;
    assert_eq!(r.len(), 1);
    assert_eq!(
        (r[0].state.as_str(), r[0].stop_reason.as_deref()),
        ("erasing", Some("create_failed"))
    );
    assert_eq!(volume::created("v_cfail"), 0);
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.rows_deleted, 1);
    assert!(rows(&w, "v_cfail").await.is_empty());
    assert_eq!(
        volume::deleted("v_cfail", "other"),
        1,
        "create_failed counts under other"
    );
}

// ---------- release ----------

#[tokio::test]
async fn the_lease_is_released_only_after_the_barrier_clears() {
    let w = world(
        one_call("t1", "vt_rel"),
        Opts {
            tools: vec!["vt_rel"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_rel", "principal").await;
    add_tool(&w, "vt_rel", json!([decl("v_rel", "/data")]), 30, true).await;
    let row = seed_row(&w, "v_rel", w.alice, None).await;
    // A pod of the Job lingers for three barrier polls.
    w.jobs.set_pods_with_volume_clearing(row.id, 1, 3);
    run(&w, "c1").await;
    assert_eq!(
        seen(&w, "t1"),
        ("ok".to_string(), false),
        "the result does not wait for the release"
    );
    wait_state(&w, row.id, "ready").await;
    let b = w.jobs.volume_barriers();
    assert_eq!(b.len(), 1);
    assert_eq!(b[0].1, vec![row.id]);
    assert_eq!(Some(b[0].0.clone()), w.jobs.volume_jobs()[0].job_name);
}

#[tokio::test]
async fn a_barrier_that_times_out_leaves_the_volume_busy_until_the_lease_lapses_and_the_sweep_finds_no_pod(
) {
    let w = world(
        one_call("t1", "vt_lapse"),
        Opts {
            tools: vec!["vt_lapse"],
            lease: Some(Duration::from_millis(300)),
            barrier: Some(Duration::from_millis(300)),
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_lapse", "principal").await;
    add_tool(&w, "vt_lapse", json!([decl("v_lapse", "/data")]), 30, true).await;
    let row = seed_row(&w, "v_lapse", w.alice, None).await;
    w.jobs.set_pods_with_volume(row.id, 1);
    run(&w, "c1").await;
    assert_eq!(seen(&w, "t1"), ("ok".to_string(), false));
    // The barrier gave up, the heartbeat stopped, the lease lapses.
    poll("the lease to lapse", || async {
        vol::lapsed_busy(&w.pool).await.unwrap().len() == 1
    })
    .await;
    let r = vol::get_instance(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!(r.state, "busy");
    assert_eq!(vol::lapsed_busy(&w.pool).await.unwrap().len(), 1);
    // A pod remains: the sweep leaves it busy.
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.returned, 0);
    assert_eq!(
        vol::get_instance(&w.pool, row.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "busy"
    );
    // The pod is gone: the volume is ready again (data intact: not erasing).
    w.jobs.set_pods_with_volume(row.id, 0);
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.returned, 1);
    let r = vol::get_instance(&w.pool, row.id).await.unwrap().unwrap();
    assert_eq!((r.state.as_str(), r.owner_instance), ("ready", None));
}

#[tokio::test]
async fn a_cancelled_call_still_releases_its_volume() {
    let w = world(
        one_call("t1", "vt_cancel"),
        Opts {
            tools: vec!["vt_cancel"],
            holds: vec![("vt_cancel", Duration::from_secs(120))],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_cancel", "principal").await;
    add_tool(
        &w,
        "vt_cancel",
        json!([decl("v_cancel", "/data")]),
        300,
        true,
    )
    .await;
    let r = spawn_turn(&w, "c1").await;
    wait_jobs(&w, 1).await;
    let row = rows(&w, "v_cancel").await.remove(0);
    assert_eq!(
        vol::get_instance(&w.pool, row.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "busy"
    );
    r.handle.abort();
    wait_state(&w, row.id, "ready").await;
    assert_eq!(w.jobs.volume_barriers().len(), 1);
}

#[tokio::test]
async fn an_erase_during_a_call_cancels_it_and_the_pvc_is_deleted() {
    let w = world(
        one_call("t1", "vt_erase"),
        Opts {
            tools: vec!["vt_erase"],
            holds: vec![("vt_erase", Duration::from_secs(120))],
            lease: Some(Duration::from_millis(300)),
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_erase", "conversation").await;
    add_tool(
        &w,
        "vt_erase",
        json!([decl("v_erase", "/notes")]),
        300,
        true,
    )
    .await;
    let r = spawn_turn(&w, "c1").await;
    wait_jobs(&w, 1).await;
    let row = rows(&w, "v_erase").await.remove(0);
    // What the conversation erase does in its transaction, then what the route does after the commit.
    let mut tx = w.pool.begin().await.unwrap();
    let pending = vol::erase_conversation(&mut tx, row.conversation_id.unwrap())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(pending, [row.pvc_name.clone()]);
    volume::delete_pvcs(w.jobs.as_ref(), &pending).await;
    finish(r).await;
    let (text, err) = seen(&w, "t1");
    assert!(
        err && text == "the volume 'v_erase' was removed during the call",
        "{text}"
    );
    assert!(w.jobs.pvc_names().is_empty(), "the PVC was deleted");
    assert_eq!(w.jobs.volume_deletes(), [row.pvc_name.clone()]);
    // The sweep drops the row (the PVC is already gone).
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.rows_deleted, 1);
    assert!(rows(&w, "v_erase").await.is_empty());
    assert_eq!(volume::deleted("v_erase", "erased"), 1);
}

// ---------- mounts ----------

#[tokio::test]
async fn a_deployment_volume_is_mounted_read_only_with_no_row_and_no_lease() {
    let w = world(
        one_call("t1", "vt_dep"),
        Opts {
            tools: vec!["vt_dep"],
            ..Default::default()
        },
    )
    .await;
    put_deployment(&w, "v_dep", "ref-data").await;
    add_tool(
        &w,
        "vt_dep",
        json!([{"class": "v_dep", "path": "/ref", "read_only": false}]),
        30,
        true,
    )
    .await;
    run(&w, "c1").await;
    assert_eq!(seen(&w, "t1"), ("ok".to_string(), false));
    assert_eq!(
        w.jobs.volume_jobs()[0].mounts,
        [VolumeMount {
            claim: "ref-data".into(),
            path: "/ref".into(),
            read_only: true,
            volume_id: None
        }]
    );
    assert!(rows(&w, "v_dep").await.is_empty());
    assert_eq!(w.jobs.volume_creates(), 0);
    assert!(w.jobs.volume_barriers().is_empty(), "nothing to release");
    assert!(w.jobs.volume_jobs()[0].pod_labels.is_empty());
}

#[tokio::test]
async fn a_sandbox_work_volume_replaces_the_work_mount_and_the_description_says_so() {
    let w = world(
        vec![
            call_turn(
                "t1",
                SANDBOX_EXEC_TOOL,
                json!({"sandbox": "box_work", "argv": ["/bin/echo", "hi"]}),
            ),
            done(),
        ],
        Opts {
            tools: vec!["sandbox-box_work"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_work", "principal").await;
    put_deployment(&w, "v_ref2", "ref2-data").await;
    add_sandbox(
        &w,
        "box_work",
        vec![
            VolumeDecl {
                class: "v_work".into(),
                path: "/work".into(),
                read_only: None,
            },
            VolumeDecl {
                class: "v_ref2".into(),
                path: "/ref".into(),
                read_only: Some(true),
            },
        ],
    )
    .await;
    grant_both(&w.pool, &w.alice, CHAN, "volume:v_ref2").await;
    run(&w, "c1").await;
    let (text, err) = seen(&w, "t1");
    assert!(!err, "{text}");
    let row = rows(&w, "v_work").await.remove(0);
    let job = &w.jobs.volume_jobs()[0];
    assert_eq!(job.tool, "sandbox-box_work");
    assert_eq!(
        job.mounts[0],
        VolumeMount {
            claim: row.pvc_name.clone(),
            path: "/work".into(),
            read_only: false,
            volume_id: Some(row.id)
        }
    );
    assert_eq!(
        job.mounts[1],
        VolumeMount {
            claim: "ref2-data".into(),
            path: "/ref".into(),
            read_only: true,
            volume_id: None
        }
    );
    let desc = w.llm.requests()[0]
        .tools
        .iter()
        .find(|t| t.name == SANDBOX_EXEC_TOOL)
        .unwrap()
        .description
        .clone();
    assert!(
        !desc.contains("are lost when the call ends"),
        "a /work volume contradicts the fresh-container sentence: {desc}"
    );
    assert!(
        desc.contains("Files in /work persist across conversations."),
        "{desc}"
    );
    assert!(desc.contains("/ref is read-only shared data."), "{desc}");
}

#[tokio::test]
async fn a_conversation_volume_sentence_and_a_plain_sandbox_description() {
    let w = world(vec![done()], Opts::default()).await;
    put_class(&w, "v_cs", "conversation").await;
    add_sandbox(
        &w,
        "box_cs",
        vec![VolumeDecl {
            class: "v_cs".into(),
            path: "/notes".into(),
            read_only: None,
        }],
    )
    .await;
    add_sandbox(&w, "box_plain", vec![]).await;
    run(&w, "c1").await;
    let desc = w.llm.requests()[0]
        .tools
        .iter()
        .find(|t| t.name == SANDBOX_EXEC_TOOL)
        .unwrap()
        .description
        .clone();
    let line = |name: &str| {
        desc.lines()
            .find(|l| l.starts_with(&format!("- {name} ")))
            .unwrap()
            .to_string()
    };
    assert!(
        line("box_cs").contains("Files in /notes persist for this conversation."),
        "{desc}"
    );
    assert!(
        !line("box_plain").contains("persist for this conversation")
            && !line("box_plain").contains("read-only shared"),
        "{desc}"
    );
}

// ---------- the sweep ----------

#[tokio::test]
async fn an_idle_volume_goes_erasing_its_pvc_is_deleted_and_the_row_dropped() {
    let w = world(vec![done()], Opts::default()).await;
    put_class(&w, "v_idle", "principal").await;
    let row = seed_row(&w, "v_idle", w.alice, None).await;
    // The PVC the first call would have made.
    w.jobs
        .volume_create(&kubeclaw_coordinator::jobs::VolumeSpec {
            pvc_name: row.pvc_name.clone(),
            volume_id: row.id,
            class: "v_idle".into(),
            size_mib: 128,
            storage_class: None,
        })
        .await
        .unwrap();
    // Not idle yet.
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!((report.idled, report.rows_deleted), (0, 0));
    assert_eq!(report.live, 1);
    assert_eq!(volume::active(), 1);
    sqlx::query(
        "UPDATE managed_volume SET last_used_at = now() - interval '31 days' WHERE id = $1",
    )
    .bind(row.id)
    .execute(&w.pool)
    .await
    .unwrap();
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!((report.idled, report.rows_deleted), (1, 1));
    assert!(w.jobs.pvc_names().is_empty());
    assert!(rows(&w, "v_idle").await.is_empty());
    assert_eq!(volume::deleted("v_idle", "idle"), 1);
    assert_eq!(report.live, 0);
}

#[tokio::test]
async fn a_failing_pvc_delete_keeps_the_row_and_counts_a_failure() {
    let w = world(vec![done()], Opts::default()).await;
    put_class(&w, "v_dfail", "principal").await;
    let row = seed_row(&w, "v_dfail", w.alice, None).await;
    w.jobs
        .volume_create(&kubeclaw_coordinator::jobs::VolumeSpec {
            pvc_name: row.pvc_name.clone(),
            volume_id: row.id,
            class: "v_dfail".into(),
            size_mib: 128,
            storage_class: None,
        })
        .await
        .unwrap();
    assert!(vol::mark_erasing(&w.pool, row.id, "operator")
        .await
        .unwrap());
    w.jobs.set_volume_delete_fails(true);
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!((report.rows_deleted, report.delete_failures), (0, 1));
    assert_eq!(
        rows(&w, "v_dfail").await.len(),
        1,
        "still counted against the caps"
    );
    assert_eq!(volume::delete_failures("v_dfail"), 1);
    w.jobs.set_volume_delete_fails(false);
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.rows_deleted, 1);
    assert_eq!(volume::deleted("v_dfail", "operator"), 1);
}

#[tokio::test]
async fn the_sweep_cleans_up_with_the_switch_off_but_not_without_kubernetes() {
    let w = world(
        vec![done()],
        Opts {
            enabled: false,
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_swoff", "principal").await;
    let row = seed_row(&w, "v_swoff", w.alice, None).await;
    assert!(vol::mark_erasing(&w.pool, row.id, "erased").await.unwrap());
    // No PVC rights: store-only steps run, PVC steps do not.
    w.jobs.set_volume_available(false);
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.rows_deleted, 0);
    assert_eq!(rows(&w, "v_swoff").await.len(), 1);
    // The switch is off but the runner may delete: the erasing row goes.
    w.jobs.set_volume_available(true);
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.rows_deleted, 1);
}

#[tokio::test]
async fn orphan_pvcs_are_deleted_only_when_nothing_accounts_for_them() {
    let w = world(vec![done()], Opts::default()).await;
    put_class(&w, "v_orph", "principal").await;
    let name = |n: u64| kubeclaw_coordinator::jobs::volume_pvc_name(vid(n));
    // A deployment class whose claim is a PVC that looks managed (old, labelled): the claim guard keeps it.
    put_deployment(&w, "v_orph_dep", &name(1)).await;
    w.jobs.insert_pvc(&name(1), pvc(vid(1), 60, false));
    // Young: its row may simply not be visible yet.
    w.jobs.insert_pvc(&name(2), pvc(vid(2), 1, false));
    // Owned by something: never ours.
    w.jobs.insert_pvc(&name(3), pvc(vid(3), 60, true));
    // Being deleted already.
    let mut deleting = pvc(vid(4), 60, false);
    deleting.deleting = true;
    w.jobs.insert_pvc(&name(4), deleting);
    // A row accounts for it.
    let row = seed_row(&w, "v_orph", w.alice, None).await;
    w.jobs.insert_pvc(&row.pvc_name, pvc(row.id, 60, false));
    // The orphan.
    w.jobs.insert_pvc(&name(5), pvc(vid(5), 60, false));
    let before = volume::deleted("unknown", "orphan");
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.orphans_deleted, 1);
    assert_eq!(volume::deleted("unknown", "orphan"), before + 1);
    let mut left = w.jobs.pvc_names();
    left.sort();
    let mut want = vec![name(1), name(2), name(3), name(4), row.pvc_name.clone()];
    want.sort();
    assert_eq!(left, want);
    assert_eq!(w.jobs.volume_deletes(), [name(5)]);
}

// ---------- metrics ----------

#[tokio::test]
async fn the_volume_metric_families_are_rendered() {
    let w = world(
        one_call("t1", "vt_met"),
        Opts {
            tools: vec!["vt_met"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_met", "principal").await;
    add_tool(&w, "vt_met", json!([decl("v_met", "/data")]), 30, true).await;
    run(&w, "c1").await;
    let row = rows(&w, "v_met").await.remove(0);
    wait_state(&w, row.id, "ready").await;
    sqlx::query(
        "UPDATE managed_volume SET last_used_at = now() - interval '40 days' WHERE id = $1",
    )
    .bind(row.id)
    .execute(&w.pool)
    .await
    .unwrap();
    sweep_once(&w.deps).await.unwrap();
    let text = kubeclaw_coordinator::metrics::render_all();
    for (name, kind) in [
        ("kubeclaw_volume_created_total", "counter"),
        ("kubeclaw_volume_deleted_total", "counter"),
        ("kubeclaw_volume_busy_total", "counter"),
        ("kubeclaw_volume_delete_failures_total", "counter"),
        ("kubeclaw_volume_active", "gauge"),
    ] {
        assert!(text.contains(&format!("# HELP {name} ")), "{name}: {text}");
        assert!(
            text.contains(&format!("# TYPE {name} {kind}\n")),
            "{name}: {text}"
        );
    }
    assert!(
        text.contains("kubeclaw_volume_created_total{class=\"v_met\"} 1"),
        "{text}"
    );
    assert!(
        text.contains("kubeclaw_volume_deleted_total{class=\"v_met\",reason=\"idle\"} 1"),
        "{text}"
    );
}

// ---------- review fixes ----------

#[tokio::test]
async fn losing_one_of_two_volumes_cancels_the_call_and_the_other_is_released() {
    let w = world(
        one_call("t1", "vt_two_lost"),
        Opts {
            tools: vec!["vt_two_lost"],
            holds: vec![("vt_two_lost", Duration::from_secs(120))],
            lease: Some(Duration::from_millis(300)),
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_lost_a", "principal").await;
    put_class(&w, "v_lost_b", "principal").await;
    add_tool(
        &w,
        "vt_two_lost",
        json!([decl("v_lost_a", "/a"), decl("v_lost_b", "/b")]),
        300,
        true,
    )
    .await;
    let r = spawn_turn(&w, "c1").await;
    wait_jobs(&w, 1).await;
    let a = rows(&w, "v_lost_a").await.remove(0);
    let b = rows(&w, "v_lost_b").await.remove(0);
    assert!(vol::mark_erasing(&w.pool, b.id, "operator").await.unwrap());
    finish(r).await;
    let (text, err) = seen(&w, "t1");
    assert!(
        err && text == "the volume 'v_lost_b' was removed during the call",
        "{text}"
    );
    wait_state(&w, a.id, "ready").await;
}

async fn trigger(w: &W, body: &str) {
    sqlx::query(&format!(
        "CREATE FUNCTION vol_prov_guard() RETURNS trigger AS $$ BEGIN IF NEW.provisioned_at IS NOT NULL AND OLD.provisioned_at IS NULL THEN {body} END IF; RETURN NEW; END $$ LANGUAGE plpgsql"
    ))
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER vol_prov_guard BEFORE UPDATE ON managed_volume FOR EACH ROW EXECUTE FUNCTION vol_prov_guard()")
        .execute(&w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_row_that_cannot_be_confirmed_refuses_the_call() {
    // The confirmation affects no row (the row was erased meanwhile): the volume is being deleted.
    let w = world(
        one_call("t1", "vt_prov"),
        Opts {
            tools: vec!["vt_prov"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_prov", "principal").await;
    add_tool(&w, "vt_prov", json!([decl("v_prov", "/data")]), 30, true).await;
    trigger(&w, "RETURN NULL;").await;
    run(&w, "c1").await;
    let (text, err) = seen(&w, "t1");
    assert!(
        err && text == "the volume 'v_prov' is being deleted",
        "{text}"
    );
    assert!(w.jobs.volume_jobs().is_empty());
    assert_eq!(volume::created("v_prov"), 0);

    // The confirmation fails twice (one retry): the volume is unavailable, and the unconfirmed row is left for the sweep.
    let w = world(
        one_call("t1", "vt_prov2"),
        Opts {
            tools: vec!["vt_prov2"],
            ..Default::default()
        },
    )
    .await;
    put_class(&w, "v_prov2", "principal").await;
    add_tool(&w, "vt_prov2", json!([decl("v_prov2", "/data")]), 30, true).await;
    trigger(&w, "RAISE EXCEPTION 'no';").await;
    run(&w, "c1").await;
    let (text, err) = seen(&w, "t1");
    assert!(
        err && text == "the volume 'v_prov2' is unavailable; try again",
        "{text}"
    );
    assert!(w.jobs.volume_jobs().is_empty());
}

#[tokio::test]
async fn calls_that_create_two_volumes_in_opposite_orders_both_succeed() {
    let w = world(
        vec![done()],
        Opts {
            caps: Caps {
                per_principal: 100,
                principal_mib: 1_000_000,
                total: 1000,
            },
            ..Default::default()
        },
    )
    .await;
    for n in 0..12 {
        let (a, b) = (format!("v_ord_a{n}"), format!("v_ord_b{n}"));
        put_class(&w, &a, "principal").await;
        put_class(&w, &b, "principal").await;
        let decls = |x: &str, y: &str| {
            vec![
                VolumeDecl {
                    class: x.into(),
                    path: "/x".into(),
                    read_only: None,
                },
                VolumeDecl {
                    class: y.into(),
                    path: "/y".into(),
                    read_only: None,
                },
            ]
        };
        let mut handles = Vec::new();
        for (i, ds) in [decls(&a, &b), decls(&b, &a)].into_iter().enumerate() {
            let ctx = turn_ctx(&w.pool, w.alice, CHAN, &format!("ord{n}-{i}")).await;
            let deps = w.deps.clone();
            handles.push(tokio::spawn(async move {
                let mut inv = kubeclaw_coordinator::jobs::ToolInvocation {
                    tool: "t".into(),
                    arguments: Value::Null,
                    turn_id: "t".into(),
                    workspace: "/w".into(),
                    exec_spec: None,
                    mounts: vec![],
                    job_id: None,
                    scope: kubeclaw_broker::ScopeClaim::Unscoped,
                    egress_admitted: None,
                };
                let held =
                    volume::prepare(&deps, &ctx, &ds, "t", &mut inv, Duration::from_secs(20))
                        .await
                        .map_err(|e| e.text);
                let ok = held.as_ref().map(|_| ()).map_err(|e| e.clone());
                drop(held);
                ok
            }));
        }
        for h in handles {
            let r = tokio::time::timeout(HANG, h).await.unwrap().unwrap();
            assert!(r.is_ok(), "round {n}: {r:?}");
        }
    }
}

#[tokio::test]
async fn a_declaration_naming_a_class_twice_is_refused() {
    let w = world(vec![done()], Opts::default()).await;
    put_class(&w, "v_dup", "principal").await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let decls = vec![
        VolumeDecl {
            class: "v_dup".into(),
            path: "/a".into(),
            read_only: None,
        },
        VolumeDecl {
            class: "v_dup".into(),
            path: "/b".into(),
            read_only: None,
        },
    ];
    let mut inv = kubeclaw_coordinator::jobs::ToolInvocation {
        tool: "t".into(),
        arguments: Value::Null,
        turn_id: "t".into(),
        workspace: "/w".into(),
        exec_spec: None,
        mounts: vec![],
        job_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
        egress_admitted: None,
    };
    assert!(
        volume::prepare(&w.deps, &ctx, &decls, "t", &mut inv, Duration::from_secs(5))
            .await
            .is_err()
    );
    assert!(rows(&w, "v_dup").await.is_empty());
}

#[tokio::test]
async fn six_queued_calls_on_one_volume_all_succeed_within_the_deadline() {
    let w = world(vec![done()], Opts::default()).await;
    put_class(&w, "v_queue", "principal").await;
    let decls = vec![VolumeDecl {
        class: "v_queue".into(),
        path: "/q".into(),
        read_only: None,
    }];
    let mut handles = Vec::new();
    for i in 0..6 {
        let ctx = turn_ctx(&w.pool, w.alice, CHAN, &format!("queue-{i}")).await;
        let deps = w.deps.clone();
        let decls = decls.clone();
        handles.push(tokio::spawn(async move {
            let mut inv = kubeclaw_coordinator::jobs::ToolInvocation {
                tool: "t".into(),
                arguments: Value::Null,
                turn_id: "t".into(),
                workspace: "/w".into(),
                exec_spec: None,
                mounts: vec![],
                job_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
                egress_admitted: None,
            };
            let held = volume::prepare(&deps, &ctx, &decls, "t", &mut inv, Duration::from_secs(30))
                .await
                .map_err(|e| e.text);
            // A short "Job".
            tokio::time::sleep(Duration::from_millis(50)).await;
            held.map(|_| ())
        }));
    }
    for h in handles {
        let r = tokio::time::timeout(HANG, h).await.unwrap().unwrap();
        assert!(r.is_ok(), "{r:?}");
    }
    assert_eq!(rows(&w, "v_queue").await.len(), 1);
}
