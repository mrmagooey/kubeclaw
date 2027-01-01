//! Warm sandboxes in the turn loop (docs/specs/2026-11-26-v2-warm-sandboxes.md W2, W5-W13): claim/start/exec/release through the Fake runner's
//! pods, busy handling, caps, the sweep, `first_use`, erase and the metrics. Real `run_turn`, real Postgres.
//!
//! The metric counters are process-global: every test names its sandboxes uniquely.

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::{
    done, grant_both, insert_channel, insert_user, result_block, result_text, rich_deps, turn_ctx,
};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::fake_sync::Gate;
use kubeclaw_coordinator::jobs::{
    FakeJobRunner, JobRunner, WarmExecError, WarmPhase, WarmPodSpec, WorkSource,
};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::warm_sweep::sweep_once;
use kubeclaw_coordinator::turn::approval::Decision;
use kubeclaw_coordinator::turn::control::{
    Admission, Canceller, Entered, Owner, SandboxWarm, SlotKey, TurnControl,
};
use kubeclaw_coordinator::turn::sandbox::{self, exec_total, SandboxEntry, SANDBOX_EXEC_TOOL};
use kubeclaw_coordinator::turn::{OutboundRich, TurnKind};
use kubeclaw_coordinator::{run_turn, FakeCapability, OutboundSink, RouteOutcome, TurnDeps};
use kubeclaw_store::sandbox::SandboxManifest;
use kubeclaw_store::warm_sandbox::{self as store, Caps, NewWarm, WarmRow};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const CHAN: &str = "chan-1";
const NATIVE: &str = "alice-native";
const HANG: Duration = Duration::from_secs(30);
const IMAGE: &str =
    "registry.example/box@sha256:0000000000000000000000000000000000000000000000000000000000000000";
const NOTE: &str = "(a new sandbox was started; earlier files in /work are gone)";

// ---------- harness ----------

#[derive(Default)]
struct Sink {
    prompts: Mutex<Vec<String>>,
}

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
    async fn send_ephemeral_reply(
        &self,
        _running: &str,
        _fresh: &str,
        _conv: &str,
        text: &str,
    ) -> RouteOutcome {
        self.prompts.lock().unwrap().push(text.to_string());
        RouteOutcome::Delivered
    }
}

/// One registered warm (or per-call) sandbox.
#[derive(Clone)]
struct Sb {
    name: String,
    approval: &'static str,
    commands: Value,
    warm: Option<Value>,
}

fn warm_sb(name: &str, approval: &'static str, allow: &[&str]) -> Sb {
    Sb {
        name: name.to_string(),
        approval,
        commands: json!({"mode": "allowlist", "allow": allow}),
        warm: Some(json!({"idle_seconds": 900, "max_seconds": 3600})),
    }
}

fn manifest(s: &Sb) -> SandboxManifest {
    SandboxManifest {
        name: s.name.clone(),
        image: IMAGE.to_string(),
        description: format!("the {} sandbox", s.name),
        commands: s.commands.clone(),
        network: "none".to_string(),
        credentials: vec![],
        runtime_class: None,
        limits: json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256}),
        approval: s.approval.to_string(),
        warm: s.warm.clone(),
        run_as: None,
        volumes: vec![],
        export: true,
    }
}

fn fingerprint(s: &Sb) -> String {
    SandboxEntry::from_manifest(&manifest(s))
        .unwrap()
        .with_warm_switch(true)
        .fingerprint()
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    sink: Arc<Sink>,
    llm: Arc<FakeLlm>,
    jobs: Arc<FakeJobRunner>,
    deps: Arc<TurnDeps>,
}

struct Opts {
    /// `KUBECLAW_SANDBOX_WARM`; `None` = switched off.
    warm: Option<SandboxWarm>,
    lease: Option<Duration>,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            warm: Some(SandboxWarm {
                enabled: true,
                max_seconds: 3600,
                per_principal: 5,
                total: 50,
                task_max_seconds: 86400,
                task_per_principal: 4,
            }),
            lease: None,
        }
    }
}

async fn world(script: Vec<Vec<StreamEvent>>, sandboxes: Vec<Sb>, opts: Opts) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    let mut canned = HashMap::new();
    for s in &sandboxes {
        kubeclaw_store::sandbox::put(&pool, &manifest(s))
            .await
            .unwrap();
        grant_both(&pool, &alice, CHAN, &format!("sandbox:{}", s.name)).await;
        canned.insert(
            format!("sandbox-{}", s.name),
            kubeclaw_coordinator::jobs::JobResult::Ok(
                json!({"content": [{"type": "text", "text": "per-call-out"}], "isError": false}),
            ),
        );
    }
    let cap = FakeCapability::new(vec![], HashMap::<String, CallResult>::new());
    let jobs = Arc::new(FakeJobRunner::new(canned));
    let sink = Arc::new(Sink::default());
    let llm = Arc::new(FakeLlm::scripted(script));
    let mut d = rich_deps(pool.clone(), llm.clone(), Arc::new(cap), sink.clone());
    d.jobs = jobs.clone();
    let mut control = TurnControl::default()
        .with_sandbox_exec(true)
        .with_approval_timeout(Duration::from_secs(60));
    if let Some(w) = opts.warm {
        control = control.with_sandbox_warm(w);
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
        sink,
        llm,
        jobs,
        deps: Arc::new(d),
    }
}

fn call(id: &str, args: Value) -> StreamEvent {
    StreamEvent::ToolCall {
        id: id.into(),
        name: SANDBOX_EXEC_TOOL.into(),
        arguments: args,
    }
}

fn batch(calls: Vec<StreamEvent>) -> Vec<StreamEvent> {
    let mut v = calls;
    v.push(StreamEvent::End {
        stop_reason: "tool_use".into(),
    });
    v
}

fn args(sandbox: &str, argv: Value) -> Value {
    json!({"sandbox": sandbox, "argv": argv})
}

async fn run_conv(w: &W, conv: &str) {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.kind = TurnKind::Inbound;
    ctx.native_identity = Some(NATIVE.to_string());
    run_turn(&w.deps, ctx, Some("go".into()), Vec::new())
        .await
        .expect("run_turn");
}

async fn run(w: &W) {
    run_conv(w, "c1").await;
}

struct Running {
    handle: tokio::task::JoinHandle<anyhow::Result<RouteOutcome>>,
}

async fn spawn_turn(w: &W, conv: &str) -> Running {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.native_identity = Some(NATIVE.to_string());
    let turn_id = ctx.turn_id.0.clone();
    let slot = match w.deps.turn_control.enter(
        SlotKey::new(CHAN, conv),
        Admission {
            turn_id,
            owner: Owner::new(w.alice, NATIVE),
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

async fn prompt(w: &W, n: usize) -> String {
    tokio::time::timeout(HANG, async {
        loop {
            if let Some(text) = w.sink.prompts.lock().unwrap().get(n - 1) {
                return text.split("/approve ").nth(1).unwrap()[..6].to_string();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("prompt {n} never arrived"))
}

async fn decide(w: &W, conv: &str, code: &str, d: Decision) {
    common::decide_code(&w.deps, &SlotKey::new(CHAN, conv), &Owner::new(w.alice, NATIVE), code, d).await.expect("decide");
}

fn prompts(w: &W) -> usize {
    w.sink.prompts.lock().unwrap().len()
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

async fn conv_id(w: &W, conv: &str) -> Uuid {
    turn_ctx(&w.pool, w.alice, CHAN, conv).await.conversation.0
}

/// (state, generation, stop_reason, approved_commands) of every row of a sandbox, oldest first.
async fn rows(w: &W, sandbox: &str) -> Vec<(String, i32, Option<String>, Vec<String>)> {
    sqlx::query_as("SELECT state, generation, stop_reason, approved_commands FROM warm_sandbox WHERE sandbox = $1 ORDER BY created_at, id")
        .bind(sandbox)
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

async fn row_id(w: &W, sandbox: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM warm_sandbox WHERE sandbox = $1 AND state <> 'stopping'")
        .bind(sandbox)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

fn pod_of(id: Uuid) -> String {
    format!("kc-warm-{}", &id.simple().to_string()[..12])
}

/// Inserts a row (owned by someone else) and its pod, as another process would have left them.
async fn seed(w: &W, sb: &Sb, conv: Uuid, state: &str, approved: Option<&str>) -> (WarmRow, Uuid) {
    let id = Uuid::new_v4();
    let other = Uuid::new_v4();
    let pod = pod_of(id);
    let fp = fingerprint(sb);
    let row = store::start_row(
        &w.pool,
        &NewWarm {
            id,
            sandbox: &sb.name,
            principal: w.alice.0,
            conversation_id: conv,
            task_id: None,
            pod_name: &pod,
            fingerprint: &fp,
            lifetime: Duration::from_secs(3600),
        },
        Caps {
            per_principal: 10,
            task_per_principal: 10,
            total: 100,
        },
        other,
        Duration::from_secs(3600),
    )
    .await
    .unwrap();
    let entry = SandboxEntry::from_manifest(&manifest(sb)).unwrap();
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
    if state != "starting" {
        assert!(
            store::mark_busy(&w.pool, id, other, Duration::from_secs(3600))
                .await
                .unwrap()
        );
    }
    if state == "ready" {
        assert!(store::release(&w.pool, id, other, approved).await.unwrap());
    }
    (row, other)
}

// ---------- start, reuse, per-call fallback ----------

#[tokio::test]
async fn the_first_call_starts_a_pod_and_the_second_reuses_it() {
    let s = warm_sb("w_reuse", "never", &["/bin/touch", "/bin/ls"]);
    let w = world(
        vec![
            batch(vec![
                call("c1", args("w_reuse", json!(["touch", "/work/x"]))),
                call("c2", args("w_reuse", json!(["ls", "/work"]))),
            ]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    run(&w).await;
    assert_eq!(
        seen(&w, "c1"),
        ("/bin/touch /work/x".to_string(), false),
        "the first call's result carries no reset note"
    );
    assert_eq!(seen(&w, "c2"), ("/bin/ls /work".to_string(), false));
    assert_eq!(w.jobs.warm_starts(), 1);
    assert_eq!(w.jobs.warm_execs(), 2);
    assert!(w.jobs.received().is_empty(), "no per-call Job was created");
    let log = w.jobs.warm_exec_log();
    assert_eq!(log[0].0, log[1].0, "both calls ran in the same pod");
    assert!(
        log[0].1.ends_with(b"\n") || !log[0].1.contains(&b'\n'),
        "one line"
    );
    let spec: Value = serde_json::from_slice(&log[0].1).unwrap();
    assert_eq!(spec["argv"], json!(["/bin/touch", "/work/x"]));
    assert_eq!(
        (spec["cwd"].as_str(), spec["v"].as_u64()),
        (Some("/work"), Some(1))
    );
    let r = rows(&w, "w_reuse").await;
    assert_eq!(r.len(), 1);
    assert_eq!((r[0].0.as_str(), r[0].1), ("ready", 1));
    let id = row_id(&w, "w_reuse").await;
    assert_eq!(log[0].0, pod_of(id));
    let pod = w.jobs.warm_pod_spec(&log[0].0).unwrap();
    assert_eq!(pod.warm_id, id);
    assert_eq!(pod.lifetime, Duration::from_secs(3600));
    assert_eq!(sandbox::warm_starts("w_reuse"), 1);
    assert_eq!(exec_total("w_reuse", "ok"), 2);
}

#[tokio::test]
async fn with_the_switch_off_a_warm_sandbox_runs_per_call_and_says_so() {
    let s = warm_sb("w_off", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_off", json!(["/bin/cat", "x"])))]),
            done(),
        ],
        vec![s],
        Opts {
            warm: None,
            lease: None,
        },
    )
    .await;
    run(&w).await;
    assert_eq!(seen(&w, "c1"), ("per-call-out".to_string(), false));
    assert_eq!((w.jobs.warm_starts(), w.jobs.warm_execs()), (0, 0));
    assert_eq!(w.jobs.received().len(), 1, "a Job ran");
    assert!(rows(&w, "w_off").await.is_empty());
    let d = w.llm.requests()[0]
        .tools
        .iter()
        .find(|t| t.name == SANDBOX_EXEC_TOOL)
        .unwrap()
        .description
        .clone();
    assert!(
        d.contains("Every call starts a fresh container") && !d.contains("Files in /work persist"),
        "{d}"
    );
}

#[tokio::test]
async fn the_description_is_per_sandbox() {
    let mut s2 = warm_sb("w_desc_b", "never", &["/bin/cat"]);
    s2.warm = None;
    let w = world(
        vec![done()],
        vec![warm_sb("w_desc_a", "never", &["/bin/cat"]), s2],
        Opts::default(),
    )
    .await;
    run(&w).await;
    let d = w.llm.requests()[0]
        .tools
        .iter()
        .find(|t| t.name == SANDBOX_EXEC_TOOL)
        .unwrap()
        .description
        .clone();
    let line = |name: &str| {
        d.lines()
            .find(|l| l.starts_with(&format!("- {name} ")))
            .unwrap()
            .to_string()
    };
    assert!(line("w_desc_a").contains("Files in /work persist between calls in this conversation (up to 15 min idle, 1 h total); processes do not."), "{d}");
    assert!(
        line("w_desc_b").contains("Every call starts a fresh container"),
        "{d}"
    );
}

#[tokio::test]
async fn warm_available_false_refuses_with_the_not_enabled_text() {
    let w = world(
        vec![
            batch(vec![call("c1", args("w_na", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![warm_sb("w_na", "never", &["/bin/cat"])],
        Opts::default(),
    )
    .await;
    w.jobs.set_warm_available(false);
    run(&w).await;
    assert_eq!(
        seen(&w, "c1"),
        (
            "warm sandboxes are not enabled on this install".to_string(),
            true
        )
    );
    assert!(rows(&w, "w_na").await.is_empty());
    assert_eq!(exec_total("w_na", "refused"), 1);
}

#[tokio::test]
async fn start_failures_stop_the_row_and_say_the_sandbox_could_not_be_started() {
    let w = world(
        vec![
            batch(vec![call("c1", args("w_sf", json!(["/bin/cat"])))]),
            done(),
            batch(vec![call("c2", args("w_sf", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![warm_sb("w_sf", "never", &["/bin/cat"])],
        Opts::default(),
    )
    .await;
    w.jobs.set_warm_start_fails(true);
    run(&w).await;
    assert_eq!(
        seen(&w, "c1"),
        ("the sandbox could not be started".to_string(), true)
    );
    assert!(
        rows(&w, "w_sf").await.is_empty(),
        "a failed create may have left a pod: the row is stopped and reaped (a 404 delete is fine)"
    );
    assert_eq!(w.jobs.warm_deletes(), 1, "the pod is deleted best effort");
    // A pod that never runs: same text, and the pod is deleted best effort.
    w.jobs.set_warm_start_fails(false);
    w.jobs.set_warm_wait_fails(true);
    run_conv(&w, "c1").await;
    assert_eq!(
        seen(&w, "c2"),
        ("the sandbox could not be started".to_string(), true)
    );
    assert!(w.jobs.warm_deletes() >= 1);
    assert!(
        rows(&w, "w_sf").await.is_empty(),
        "pod and row reaped inline"
    );
    assert!(w.jobs.warm_pod_names().is_empty());
}

/// A warm start the task's network policy refused: the fixed refusal text, the row dropped at once with no pod and no delete (nothing
/// was ever created), and the refusal counted.
#[tokio::test]
async fn a_policy_failed_warm_start_is_refused_with_the_fixed_text_and_leaves_no_row() {
    let w = world(
        vec![
            batch(vec![call("c1", args("w_pf", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![warm_sb("w_pf", "never", &["/bin/cat"])],
        Opts::default(),
    )
    .await;
    w.jobs.set_warm_start_policy_failed(true);
    run(&w).await;
    assert_eq!(
        seen(&w, "c1"),
        (
            "The task's network rules could not be applied, so the tool was not started.".to_string(),
            true
        )
    );
    assert!(rows(&w, "w_pf").await.is_empty(), "no pod ever existed: the row goes at once");
    assert_eq!(w.jobs.warm_deletes(), 0, "there is no pod to delete");
    assert!(w.jobs.warm_pod_names().is_empty());
    assert_eq!(exec_total("w_pf", "refused"), 1);
}

// ---------- caps ----------

#[tokio::test]
async fn the_per_principal_and_total_caps_refuse_a_new_conversation_and_stopping_rows_count() {
    let s = warm_sb("w_cap", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_cap", json!(["/bin/cat"])))]),
            done(),
            batch(vec![call("c2", args("w_cap", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![s],
        Opts {
            warm: Some(SandboxWarm {
                enabled: true,
                max_seconds: 3600,
                per_principal: 1,
                total: 50,
                task_max_seconds: 86400,
                task_per_principal: 4,
            }),
            lease: None,
        },
    )
    .await;
    run_conv(&w, "conv-a").await;
    assert_eq!(seen(&w, "c1").1, false);
    run_conv(&w, "conv-b").await;
    assert_eq!(
        seen(&w, "c2"),
        (
            "too many warm sandboxes are running; try again later".to_string(),
            true
        )
    );
    assert_eq!(w.jobs.warm_starts(), 1, "no pod for the refused call");
    // The first row stopping still counts against the cap.
    let id = row_id(&w, "w_cap").await;
    assert!(store::mark_stopping(&w.pool, id, "idle").await.unwrap());
    assert_eq!(rows(&w, "w_cap").await.len(), 1);
}

#[tokio::test]
async fn the_total_cap_counts_every_principal() {
    let s = warm_sb("w_tot", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_tot", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![s.clone()],
        Opts {
            warm: Some(SandboxWarm {
                enabled: true,
                max_seconds: 3600,
                per_principal: 5,
                total: 1,
                task_max_seconds: 86400,
                task_per_principal: 4,
            }),
            lease: None,
        },
    )
    .await;
    // Another conversation of the same principal already holds the one total slot.
    let other = conv_id(&w, "other").await;
    let _ = seed(&w, &s, other, "ready", None).await;
    run(&w).await;
    assert_eq!(
        seen(&w, "c1"),
        (
            "too many warm sandboxes are running; try again later".to_string(),
            true
        )
    );
}

// ---------- busy ----------

#[tokio::test]
async fn a_busy_row_is_waited_for_then_refused_with_the_busy_outcome() {
    let s = warm_sb("w_busy", "never", &["/bin/cat"]);
    let a = json!({"sandbox": "w_busy", "argv": ["/bin/cat"], "timeout_seconds": 1});
    let w = world(
        vec![batch(vec![call("c1", a)]), done()],
        vec![s.clone()],
        Opts::default(),
    )
    .await;
    let conv = conv_id(&w, "c1").await;
    let _ = seed(&w, &s, conv, "busy", None).await;
    let started = std::time::Instant::now();
    run(&w).await;
    assert_eq!(
        seen(&w, "c1"),
        ("the sandbox is busy; try again".to_string(), true)
    );
    assert!(
        started.elapsed() >= Duration::from_secs(1) && started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(exec_total("w_busy", "busy"), 1);
    assert_eq!(w.jobs.warm_execs(), 0);
}

#[tokio::test]
async fn a_busy_row_that_frees_up_in_time_runs_the_call() {
    let s = warm_sb("w_wait", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_wait", json!(["/bin/cat", "x"])))]),
            done(),
        ],
        vec![s.clone()],
        Opts::default(),
    )
    .await;
    let conv = conv_id(&w, "c1").await;
    let (row, other) = seed(&w, &s, conv, "busy", None).await;
    let r = spawn_turn(&w, "c1").await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(w.jobs.warm_execs(), 0, "still waiting");
    assert!(store::release(&w.pool, row.id, other, None).await.unwrap());
    finish(r).await;
    assert_eq!(seen(&w, "c1"), ("/bin/cat x".to_string(), false));
    assert_eq!(w.jobs.warm_execs(), 1);
    assert_eq!(w.jobs.warm_starts(), 0, "the freed pod was reused");
}

#[tokio::test]
async fn cancelling_a_turn_ends_the_wait_and_leaves_the_row_alone() {
    let s = warm_sb("w_cw", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_cw", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![s.clone()],
        Opts::default(),
    )
    .await;
    let conv = conv_id(&w, "c1").await;
    let _ = seed(&w, &s, conv, "busy", None).await;
    let r = spawn_turn(&w, "c1").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let cancelled = w
        .deps
        .turn_control
        .cancel_key(&SlotKey::new(CHAN, "c1"), Canceller::Channel(CHAN.into()));
    assert_eq!(cancelled.len(), 1);
    let started = std::time::Instant::now();
    let _ = tokio::time::timeout(Duration::from_secs(10), r.handle)
        .await
        .expect("the cancelled turn ended");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "ended long before the 30 s wait: {:?}",
        started.elapsed()
    );
    assert_eq!(
        rows(&w, "w_cw").await[0].0,
        "busy",
        "the other holder's row is untouched"
    );
    assert_eq!(w.jobs.warm_execs(), 0);
}

// ---------- settings change, generation ----------

#[tokio::test]
async fn a_changed_fingerprint_restarts_the_pod_and_the_result_carries_the_reset_note() {
    let s = warm_sb("w_fp", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_fp", json!(["/bin/cat", "a"])))]),
            done(),
            batch(vec![call("c2", args("w_fp", json!(["/bin/cat", "b"])))]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    run(&w).await;
    assert_eq!(seen(&w, "c1").0, "/bin/cat a");
    sqlx::query("UPDATE sandbox_manifest SET image = $2 WHERE name = $1")
        .bind("w_fp")
        .bind(IMAGE.replace("box@", "other@"))
        .execute(&w.pool)
        .await
        .unwrap();
    run(&w).await;
    assert_eq!(seen(&w, "c2"), (format!("{NOTE}\n/bin/cat b"), false));
    assert_eq!(w.jobs.warm_starts(), 2);
    // The old pod and row were reaped inline by the restart.
    let r = rows(&w, "w_fp").await;
    assert_eq!(r.len(), 1);
    assert_eq!((r[0].0.as_str(), r[0].1), ("ready", 2));
    assert_eq!(w.jobs.warm_pod_names().len(), 1);
    assert_eq!(sandbox::warm_stops("w_fp", "changed"), 1);
}

/// A reloaded egress profile whose posture changed (here `ping`) replaces a warm `network: profile` pod at its next claim: the row's
/// fingerprint carries the profile posture, so the claim mismatches and the existing restart path runs.
#[tokio::test]
async fn a_profile_change_replaces_a_warm_profile_pod_at_its_next_claim() {
    let s = warm_sb("w_prof", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_prof", json!(["/bin/cat", "a"])))]),
            done(),
            batch(vec![call("c2", args("w_prof", json!(["/bin/cat", "b"])))]),
            done(),
            batch(vec![call("c3", args("w_prof", json!(["/bin/cat", "c"])))]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    sqlx::query("UPDATE sandbox_manifest SET network = 'profile' WHERE name = $1")
        .bind("w_prof")
        .execute(&w.pool)
        .await
        .unwrap();
    let bind = |ping: bool| {
        Arc::new(
            kubeclaw_coordinator::egress::EgressProfiles::parse(
                &json!({"profiles": [{"name": "scan", "ping": ping, "tools": [{"name": "sandbox:w_prof", "image": IMAGE}]}]})
                    .to_string(),
            )
            .unwrap(),
        )
    };
    let posture = |p: &kubeclaw_coordinator::egress::EgressProfiles| p.binding_for("sandbox:w_prof").unwrap().0.posture();
    let row_fp = || async {
        sqlx::query_scalar::<_, String>("SELECT fingerprint FROM warm_sandbox WHERE sandbox = $1 AND state <> 'stopping'")
            .bind("w_prof")
            .fetch_one(&w.pool)
            .await
            .unwrap()
    };
    let (before, after) = (bind(false), bind(true));
    w.jobs.set_egress_profiles(before.clone());
    run(&w).await;
    assert_eq!(seen(&w, "c1"), ("/bin/cat a".to_string(), false));
    assert!(row_fp().await.ends_with(&format!("|egress:{}", posture(&before))), "{}", row_fp().await);
    // An unchanged file (a reinstall of equal content) keeps the pod.
    w.jobs.set_egress_profiles(bind(false));
    run(&w).await;
    assert_eq!(seen(&w, "c2"), ("/bin/cat b".to_string(), false));
    assert_eq!(w.jobs.warm_starts(), 1);
    // The posture changes: the next claim replaces the pod.
    w.jobs.set_egress_profiles(after.clone());
    run(&w).await;
    assert_eq!(seen(&w, "c3"), (format!("{NOTE}\n/bin/cat c"), false));
    assert_eq!(w.jobs.warm_starts(), 2);
    assert_eq!(sandbox::warm_stops("w_prof", "changed"), 1);
    assert_eq!(w.jobs.warm_pod_names().len(), 1, "the old pod was deleted");
    assert!(row_fp().await.ends_with(&format!("|egress:{}", posture(&after))), "{}", row_fp().await);
    assert_ne!(posture(&before), posture(&after));
}

/// Admission/spawn consistency for sandboxes: a `network: profile` sandbox call whose profile is reloaded while its approval is
/// pending is refused before anything runs, per call (by the runner: the fixed sandbox refusal) and warm (at the warm dispatch: the
/// changed text).
#[tokio::test]
async fn a_reload_during_a_pending_sandbox_approval_refuses_the_call() {
    let bind = |ping: bool, name: &str| {
        Arc::new(
            kubeclaw_coordinator::egress::EgressProfiles::parse(
                &json!({"profiles": [{"name": "scan", "ping": ping, "tools": [{"name": format!("sandbox:{name}"), "image": IMAGE}]}]})
                    .to_string(),
            )
            .unwrap(),
        )
    };
    for warm in [false, true] {
        let mut s = warm_sb("p_gate", "always", &["/bin/cat"]);
        if !warm {
            s.warm = None;
        }
        let w = world(vec![batch(vec![call("c1", args("p_gate", json!(["/bin/cat", "a"])))]), done()], vec![s], Opts::default()).await;
        sqlx::query("UPDATE sandbox_manifest SET network = 'profile' WHERE name = $1")
            .bind("p_gate")
            .execute(&w.pool)
            .await
            .unwrap();
        w.jobs.set_egress_profiles(bind(false, "p_gate"));
        let r = spawn_turn(&w, "c1").await;
        let code = prompt(&w, 1).await;
        w.jobs.set_egress_profiles(bind(true, "p_gate"));
        decide(&w, "c1", &code, Decision::Approve).await;
        finish(r).await;
        let (text, is_error) = seen(&w, "c1");
        assert!(is_error, "warm={warm}: {text}");
        if warm {
            assert_eq!(
                text,
                "the operator's egress profile for 'sandbox:p_gate' changed while this call was being started; call the tool again"
            );
        } else {
            assert!(!text.contains("/bin/cat a"), "warm={warm}: {text}");
        }
        assert!(w.jobs.received().is_empty(), "warm={warm}: no per-call Job ran");
        assert_eq!((w.jobs.warm_starts(), w.jobs.warm_execs()), (0, 0), "warm={warm}: no pod");
    }
}

#[tokio::test]
async fn the_generation_survives_the_row_so_a_call_after_idle_expiry_gets_the_reset_note() {
    let s = warm_sb("w_gen", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_gen", json!(["/bin/cat", "a"])))]),
            done(),
            batch(vec![call("c2", args("w_gen", json!(["/bin/cat", "b"])))]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    run(&w).await;
    sqlx::query(
        "UPDATE warm_sandbox SET last_used_at = now() - interval '2 hours' WHERE sandbox = 'w_gen'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let report = sweep_once(&w.deps).await.unwrap();
    assert!(
        report
            .stopped
            .contains(&("w_gen".to_string(), "idle".to_string())),
        "{report:?}"
    );
    assert!(
        rows(&w, "w_gen").await.is_empty(),
        "stopped, pod gone, row deleted in one sweep"
    );
    assert!(w.jobs.warm_pod_names().is_empty());
    assert_eq!(sandbox::warm_stops("w_gen", "idle"), 1);
    run(&w).await;
    assert_eq!(seen(&w, "c2").0, format!("{NOTE}\n/bin/cat b"));
    assert_eq!(rows(&w, "w_gen").await[0].1, 2);
}

// ---------- failures ----------

#[tokio::test]
async fn an_exec_failure_stops_the_sandbox_and_is_never_retried() {
    let s = warm_sb("w_fail", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_fail", json!(["/bin/cat", "a"])))]),
            done(),
            batch(vec![call("c2", args("w_fail", json!(["/bin/cat", "b"])))]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    w.jobs
        .script_warm_exec(Err(WarmExecError::Connection(anyhow::anyhow!(
            "reset by peer"
        ))));
    run(&w).await;
    assert_eq!(
        seen(&w, "c1"),
        ("the sandbox connection failed".to_string(), true)
    );
    assert_eq!(w.jobs.warm_execs(), 1, "never retried");
    assert!(rows(&w, "w_fail").await.is_empty(), "stopped and reaped");
    assert!(w.jobs.warm_pod_names().is_empty(), "the pod was deleted");
    // The next call starts a replacement (generation 2, with the note).
    run(&w).await;
    assert_eq!(seen(&w, "c2").0, format!("{NOTE}\n/bin/cat b"));
    assert_eq!(sandbox::warm_stops("w_fail", "failed"), 1);
}

#[tokio::test]
async fn an_oversized_output_is_a_connection_failure() {
    let s = warm_sb("w_big", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_big", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    w.jobs.script_warm_exec(Err(WarmExecError::OutputTooLarge));
    run(&w).await;
    assert_eq!(
        seen(&w, "c1"),
        ("the sandbox connection failed".to_string(), true)
    );
}

#[tokio::test]
async fn erasing_the_conversation_while_a_call_is_busy_discards_its_output_and_deletes_the_pod() {
    let s = warm_sb("w_erase", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call(
                "c1",
                args("w_erase", json!(["/bin/cat", "secret"])),
            )]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    let gate = Arc::new(Gate::new());
    w.jobs.set_warm_exec_gate(Some(gate.clone()));
    let conv = conv_id(&w, "c1").await;
    let r = spawn_turn(&w, "c1").await;
    tokio::time::timeout(HANG, async {
        while w.jobs.warm_execs() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // What both erase transactions do (kubeclaw_store::conversation / principal_erase), then what the routes do after the commit.
    let mut tx = w.pool.begin().await.unwrap();
    let pods = store::erase_conversation(&mut tx, conv).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(pods.len(), 1);
    for p in &pods {
        w.jobs.warm_delete(p).await.unwrap();
    }
    gate.open();
    finish(r).await;
    let (text, is_error) = seen(&w, "c1");
    assert!(
        is_error && text == "the sandbox connection failed" && !text.contains("secret"),
        "{text}"
    );
    assert!(w.jobs.warm_pod_names().is_empty());
    assert!(
        rows(&w, "w_erase").await.is_empty(),
        "the failed exec finished the erased row"
    );
}

#[tokio::test]
async fn erasing_the_conversation_while_a_call_is_busy_discards_the_output_when_the_pod_survives_the_erase(
) {
    let s = warm_sb("w_erase2", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call(
                "c1",
                args("w_erase2", json!(["/bin/cat", "secret"])),
            )]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    let gate = Arc::new(Gate::new());
    w.jobs.set_warm_exec_gate(Some(gate.clone()));
    let conv = conv_id(&w, "c1").await;
    let r = spawn_turn(&w, "c1").await;
    tokio::time::timeout(HANG, async {
        while w.jobs.warm_execs() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // What both erase transactions do (kubeclaw_store::conversation / principal_erase), then what the routes do after the commit.
    let mut tx = w.pool.begin().await.unwrap();
    let pods = store::erase_conversation(&mut tx, conv).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(pods.len(), 1);
    gate.open();
    finish(r).await;
    let (text, is_error) = seen(&w, "c1");
    assert!(
        is_error && text == "the sandbox connection failed" && !text.contains("secret"),
        "{text}"
    );
    assert_eq!(
        w.jobs.warm_pod_names().len(),
        1,
        "this variant never deleted the pod: the conditional release is what discards"
    );
    assert_eq!(rows(&w, "w_erase2").await[0].2.as_deref(), Some("erased"));
}

// ---------- the sweep ----------

#[tokio::test]
async fn a_lapsed_lease_stops_the_row_and_the_sweep_deletes_its_pod() {
    let s = warm_sb("w_lapse", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_lapse", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    run(&w).await;
    sqlx::query("UPDATE warm_sandbox SET state = 'busy', owner_instance = gen_random_uuid(), lease_until = now() - interval '5 seconds' WHERE sandbox = 'w_lapse'")
        .execute(&w.pool)
        .await
        .unwrap();
    let report = sweep_once(&w.deps).await.unwrap();
    assert!(
        report
            .stopped
            .contains(&("w_lapse".to_string(), "lease".to_string())),
        "{report:?}"
    );
    assert_eq!(report.rows_deleted, 1);
    assert!(w.jobs.warm_pod_names().is_empty());
    assert_eq!(sandbox::warm_stops("w_lapse", "lease"), 1);
}

#[tokio::test]
async fn a_row_is_kept_while_its_pod_is_still_there_and_deleted_only_once_it_is_gone() {
    let s = warm_sb("w_slow", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_slow", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    run(&w).await;
    w.jobs.set_warm_delete_leaves_pod(true);
    let id = row_id(&w, "w_slow").await;
    assert!(store::mark_stopping(&w.pool, id, "idle").await.unwrap());
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.rows_deleted, 0);
    assert_eq!(rows(&w, "w_slow").await.len(), 1);
    w.jobs.set_warm_delete_leaves_pod(false);
    assert_eq!(sweep_once(&w.deps).await.unwrap().rows_deleted, 1);
    assert!(rows(&w, "w_slow").await.is_empty());
}

#[tokio::test]
async fn a_long_call_keeps_its_lease_through_the_heartbeat_and_a_starting_row_is_not_failed() {
    let s = warm_sb("w_hb", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_hb", json!(["/bin/cat", "slow"])))]),
            done(),
        ],
        vec![s.clone()],
        Opts {
            lease: Some(Duration::from_secs(2)),
            ..Opts::default()
        },
    )
    .await;
    // A `starting` row of another process, with a live lease and no pod yet.
    let other_conv = conv_id(&w, "other").await;
    let id = Uuid::new_v4();
    store::start_row(
        &w.pool,
        &NewWarm {
            id,
            sandbox: "w_hb",
            principal: w.alice.0,
            conversation_id: other_conv,
            task_id: None,
            pod_name: &pod_of(id),
            fingerprint: &fingerprint(&s),
            lifetime: Duration::from_secs(3600),
        },
        Caps {
            per_principal: 10,
            task_per_principal: 10,
            total: 100,
        },
        Uuid::new_v4(),
        Duration::from_secs(3600),
    )
    .await
    .unwrap();
    let gate = Arc::new(Gate::new());
    w.jobs.set_warm_exec_gate(Some(gate.clone()));
    let r = spawn_turn(&w, "c1").await;
    tokio::time::timeout(HANG, async {
        while w.jobs.warm_execs() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // Three leases pass; the heartbeat renewed it, so no sweep may stop the row.
    // Two leases pass; the heartbeat renewed it, so no sweep may stop the row.
    tokio::time::sleep(Duration::from_millis(4500)).await;
    let report = sweep_once(&w.deps).await.unwrap();
    assert!(
        !report.stopped.iter().any(|(_, why)| why == "lease"),
        "{report:?}"
    );
    let live = rows(&w, "w_hb").await;
    assert!(
        live.iter().any(|r| r.0 == "busy") && live.iter().any(|r| r.0 == "starting"),
        "{live:?}"
    );
    gate.open();
    finish(r).await;
    assert_eq!(seen(&w, "c1"), ("/bin/cat slow".to_string(), false));
    let r = rows(&w, "w_hb").await;
    assert!(
        r.iter().any(|r| r.0 == "ready") && r.iter().any(|r| r.0 == "starting"),
        "{r:?}"
    );
}

#[tokio::test]
async fn a_pod_that_is_gone_or_not_running_fails_the_row_but_unknown_is_not_a_failure() {
    let sb_a = warm_sb("w_ph_a", "never", &["/bin/cat"]);
    let sb_b = warm_sb("w_ph_b", "never", &["/bin/cat"]);
    let sb_c = warm_sb("w_ph_c", "never", &["/bin/cat"]);
    let w = world(
        vec![done()],
        vec![sb_a.clone(), sb_b.clone(), sb_c.clone()],
        Opts::default(),
    )
    .await;
    let conv = conv_id(&w, "c1").await;
    let (a, _) = seed(&w, &sb_a, conv, "ready", None).await;
    let (b, _) = seed(&w, &sb_b, conv, "ready", None).await;
    let (c, _) = seed(&w, &sb_c, conv, "ready", None).await;
    w.jobs.set_warm_phase(&a.pod_name, WarmPhase::Failed);
    w.jobs.set_warm_phase(&b.pod_name, WarmPhase::Unknown);
    w.jobs.warm_delete(&c.pod_name).await.unwrap();
    // Rows younger than 30 s whose pod is missing from the list are left alone (the list may predate the pod).
    let sb_d = warm_sb("w_ph_d", "never", &["/bin/cat"]);
    let (d, _) = seed(&w, &sb_d, conv, "ready", None).await;
    w.jobs.warm_delete(&d.pod_name).await.unwrap();
    sqlx::query("UPDATE warm_sandbox SET created_at = now() - interval '5 minutes' WHERE id = $1")
        .bind(c.id)
        .execute(&w.pool)
        .await
        .unwrap();
    sweep_once(&w.deps).await.unwrap();
    assert_eq!(rows(&w, "w_ph_d").await[0].0, "ready", "a young row with no pod listed is not failed");
    assert!(
        rows(&w, "w_ph_a").await.is_empty(),
        "failed pod: row stopped, pod deleted, row gone"
    );
    assert_eq!(
        rows(&w, "w_ph_b").await[0].0,
        "ready",
        "Unknown is not a failure"
    );
    assert!(rows(&w, "w_ph_c").await.is_empty(), "missing pod: failed");
    assert_eq!(sandbox::warm_stops("w_ph_a", "failed"), 1);
    assert_eq!(sandbox::warm_stops("w_ph_c", "failed"), 1);
}

#[tokio::test]
async fn losing_the_network_policy_stops_the_none_pods() {
    let s = warm_sb("w_net", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_net", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    run(&w).await;
    w.jobs.set_sandbox_network_ready(false);
    let report = sweep_once(&w.deps).await.unwrap();
    assert!(
        report
            .stopped
            .contains(&("w_net".to_string(), "network".to_string())),
        "{report:?}"
    );
    assert!(w.jobs.warm_pod_names().is_empty());
    assert!(rows(&w, "w_net").await.is_empty());
    assert_eq!(sandbox::warm_stops("w_net", "network"), 1);
}

#[tokio::test]
async fn a_failed_policy_check_leaves_the_none_pods_running_and_a_deleted_manifest_counts_as_none() {
    let s = warm_sb("w_net2", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_net2", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    run(&w).await;
    // A check that failed (timeout, API error) says nothing about the policy: nothing is stopped.
    w.jobs.set_sandbox_network_ready(false);
    w.jobs.set_sandbox_network_unknown(true);
    let report = sweep_once(&w.deps).await.unwrap();
    assert!(report.stopped.is_empty(), "{report:?}");
    assert_eq!(rows(&w, "w_net2").await.len(), 1);
    assert_eq!(w.jobs.warm_pod_names().len(), 1);
    // The sandbox was deleted from the registry: its pod may have been started as `none`, so a missing policy stops it too.
    sqlx::query("DELETE FROM sandbox_manifest WHERE name = 'w_net2'")
        .execute(&w.pool)
        .await
        .unwrap();
    w.jobs.set_sandbox_network_unknown(false);
    let report = sweep_once(&w.deps).await.unwrap();
    assert!(
        report.stopped.contains(&("w_net2".to_string(), "network".to_string())),
        "{report:?}"
    );
    assert!(rows(&w, "w_net2").await.is_empty());
}

#[tokio::test]
async fn orphan_pods_are_deleted_only_past_the_age_floor_and_pods_with_rows_never() {
    let s = warm_sb("w_orph", "never", &["/bin/cat"]);
    let w = world(vec![done()], vec![s.clone()], Opts::default()).await;
    let entry = SandboxEntry::from_manifest(&manifest(&s)).unwrap();
    let pod = |name: &str| WarmPodSpec {
        pod_name: name.into(),
        warm_id: Uuid::new_v4(),
        tool: entry.job_row("/", 60),
        lifetime: Duration::from_secs(60),
        work: WorkSource::EmptyDir,
        mounts: Vec::new(),
        // unscoped: warm pod spec fixture
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
        egress_admitted: None,
    };
    let now = chrono::Utc::now();
    w.jobs.insert_warm_pod(
        pod("kc-warm-young"),
        WarmPhase::Running,
        now - chrono::Duration::seconds(60),
    );
    w.jobs.insert_warm_pod(
        pod("kc-warm-old"),
        WarmPhase::Running,
        now - chrono::Duration::seconds(300),
    );
    w.jobs.insert_warm_pod(
        pod("kc-warm-nolabel"),
        WarmPhase::Running,
        now - chrono::Duration::seconds(300),
    );
    w.jobs.set_warm_id_hidden("kc-warm-nolabel", true);
    // An old pod WITH a row is not an orphan.
    let conv = conv_id(&w, "c1").await;
    let (row, _) = seed(&w, &s, conv, "ready", None).await;
    w.jobs
        .set_warm_created(&row.pod_name, now - chrono::Duration::seconds(600));
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.orphans_deleted, 2);
    let mut want = vec!["kc-warm-young".to_string(), row.pod_name.clone()];
    want.sort();
    assert_eq!(w.jobs.warm_pod_names(), want);
    assert_eq!(rows(&w, "w_orph").await[0].0, "ready");
}

#[tokio::test]
async fn switching_warm_off_stops_every_live_row_and_a_disabled_runner_makes_no_pod_calls() {
    let s = warm_sb("w_dis", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_dis", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    run(&w).await;
    // Another process of the same install with the switch off.
    let mut d2 = rich_deps(
        w.pool.clone(),
        w.llm.clone(),
        Arc::new(FakeCapability::new(
            vec![],
            HashMap::<String, CallResult>::new(),
        )),
        w.sink.clone(),
    );
    d2.jobs = w.jobs.clone();
    d2.turn_control = Arc::new(TurnControl::default().with_sandbox_exec(true));
    let d2 = Arc::new(d2);
    let report = sweep_once(&d2).await.unwrap();
    assert!(
        report
            .stopped
            .contains(&("w_dis".to_string(), "disabled".to_string())),
        "{report:?}"
    );
    assert!(w.jobs.warm_pod_names().is_empty());
    assert_eq!(sandbox::warm_stops("w_dis", "disabled"), 1);
}

#[tokio::test]
async fn the_gauge_and_the_exposition_carry_the_warm_families() {
    let s = warm_sb("w_gauge", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_gauge", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    run(&w).await;
    let report = sweep_once(&w.deps).await.unwrap();
    assert_eq!(report.live, 1, "the sweep's live count");
    let text = sandbox::render();
    assert!(
        text.contains("kubeclaw_sandbox_warm_starts_total{sandbox=\"w_gauge\"} 1"),
        "{text}"
    );
    for fam in [
        "# TYPE kubeclaw_sandbox_warm_stops_total counter",
        "# TYPE kubeclaw_sandbox_warm_active gauge",
    ] {
        assert!(text.contains(fam), "{fam}");
    }
}

// ---------- first_use ----------

#[tokio::test]
async fn first_use_gates_once_per_command_per_row_and_a_denied_call_records_nothing() {
    let s = warm_sb("w_fu", "first_use", &["/bin/cat", "/bin/ls"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_fu", json!(["cat", "a"])))]),
            done(),
            batch(vec![call("c2", args("w_fu", json!(["cat", "b"])))]),
            done(),
            batch(vec![call("c3", args("w_fu", json!(["cat", "c"])))]),
            done(),
            batch(vec![call("c4", args("w_fu", json!(["ls", "/work"])))]),
            done(),
        ],
        vec![s],
        Opts::default(),
    )
    .await;
    // Denied: nothing recorded, no row.
    let r = spawn_turn(&w, "c1").await;
    let code = prompt(&w, 1).await;
    decide(&w, "c1", &code, Decision::Deny).await;
    finish(r).await;
    assert!(rows(&w, "w_fu").await.is_empty());
    // Approved: runs and records the resolved command.
    let r = spawn_turn(&w, "c1").await;
    let code = prompt(&w, 2).await;
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(seen(&w, "c2"), ("/bin/cat b".to_string(), false));
    assert_eq!(rows(&w, "w_fu").await[0].3, vec!["/bin/cat".to_string()]);
    // The same command again: no prompt, audited.
    run(&w).await;
    assert_eq!(prompts(&w), 2, "no third prompt");
    assert_eq!(seen(&w, "c3"), ("/bin/cat c".to_string(), false));
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE reason = 'sandbox.first_use_preapproved' AND resource = 'sandbox:w_fu'").fetch_one(&w.pool).await.unwrap();
    assert_eq!(audited, 1);
    // Another command: gated again.
    let r = spawn_turn(&w, "c1").await;
    let code = prompt(&w, 3).await;
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(
        rows(&w, "w_fu").await[0].3,
        vec!["/bin/cat".to_string(), "/bin/ls".to_string()]
    );
    assert_eq!(w.jobs.warm_starts(), 1);
}

#[tokio::test]
async fn first_use_with_the_switch_off_is_always() {
    let s = warm_sb("w_fu_off", "first_use", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_fu_off", json!(["cat", "a"])))]),
            done(),
            batch(vec![call("c2", args("w_fu_off", json!(["cat", "b"])))]),
            done(),
        ],
        vec![s],
        Opts {
            warm: None,
            lease: None,
        },
    )
    .await;
    for (n, id) in [(1, "c1"), (2, "c2")] {
        let r = spawn_turn(&w, "c1").await;
        let code = prompt(&w, n).await;
        decide(&w, "c1", &code, Decision::Approve).await;
        finish(r).await;
        assert_eq!(seen(&w, id), ("per-call-out".to_string(), false));
    }
    let d = w.llm.requests()[0]
        .tools
        .iter()
        .find(|t| t.name == SANDBOX_EXEC_TOOL)
        .unwrap()
        .description
        .clone();
    assert!(d.contains("approved on every call"), "{d}");
}

/// A hook that runs `act` on the `n`-th `sandbox_network_ready` call of the world (1: the listing, 2: admission, 3: the warm dispatch).
fn on_ready_call(
    w: &W,
    n: usize,
    act: impl Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync + 'static,
) -> Arc<AtomicUsize> {
    let fired = Arc::new(AtomicUsize::new(0));
    let f2 = fired.clone();
    w.jobs.set_sandbox_ready_hook(Some(Arc::new(move |i| {
        if i == n {
            f2.fetch_add(1, Ordering::SeqCst);
            act()
        } else {
            Box::pin(async {})
        }
    })));
    fired
}

#[tokio::test]
async fn a_preapproved_call_whose_row_was_replaced_before_dispatch_fails_closed() {
    let s = warm_sb("w_fu_rep", "first_use", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_fu_rep", json!(["cat", "a"])))]),
            done(),
        ],
        vec![s.clone()],
        Opts::default(),
    )
    .await;
    let conv = conv_id(&w, "c1").await;
    let (old, _) = seed(&w, &s, conv, "ready", Some("/bin/cat")).await;
    let (pool, jobs, s2) = (w.pool.clone(), w.jobs.clone(), s.clone());
    let alice = w.alice.0;
    let fired = on_ready_call(&w, 3, move || {
        let (pool, jobs, s2) = (pool.clone(), jobs.clone(), s2.clone());
        Box::pin(async move {
            // The pod is replaced between the gate (which skipped the prompt) and the dispatch: a new ready row with an empty list.
            assert!(store::mark_stopping(&pool, old.id, "changed")
                .await
                .unwrap());
            let id = Uuid::new_v4();
            let other = Uuid::new_v4();
            let pod = pod_of(id);
            store::start_row(
                &pool,
                &NewWarm {
                    id,
                    sandbox: &s2.name,
                    principal: alice,
                    conversation_id: conv,
                    task_id: None,
                    pod_name: &pod,
                    fingerprint: &fingerprint(&s2),
                    lifetime: Duration::from_secs(3600),
                },
                Caps {
                    per_principal: 10,
                    task_per_principal: 10,
                    total: 100,
                },
                other,
                Duration::from_secs(3600),
            )
            .await
            .unwrap();
            let entry = SandboxEntry::from_manifest(&manifest(&s2)).unwrap();
            jobs.insert_warm_pod(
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
            store::mark_busy(&pool, id, other, Duration::from_secs(3600))
                .await
                .unwrap();
            store::release(&pool, id, other, None).await.unwrap();
        })
    });
    run(&w).await;
    assert_eq!(
        fired.load(Ordering::SeqCst),
        1,
        "the hook ran at the dispatch's readiness check"
    );
    assert_eq!(prompts(&w), 0, "the gate was skipped");
    assert_eq!(
        seen(&w, "c1"),
        ("the sandbox was replaced; try again".to_string(), true)
    );
    assert_eq!(w.jobs.warm_execs(), 0, "nothing ran");
    let live: Vec<_> = rows(&w, "w_fu_rep")
        .await
        .into_iter()
        .filter(|r| r.0 != "stopping")
        .collect();
    assert_eq!(live.len(), 1);
    assert_eq!(
        (live[0].0.as_str(), live[0].3.len()),
        ("ready", 0),
        "the replacement row was released untouched"
    );
}

#[tokio::test]
async fn an_approved_call_that_dispatches_after_replacement_seeds_only_the_row_it_ran_in() {
    let s = warm_sb("w_fu_seed", "first_use", &["/bin/cat", "/bin/ls"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_fu_seed", json!(["ls", "/work"])))]),
            done(),
        ],
        vec![s.clone()],
        Opts::default(),
    )
    .await;
    let conv = conv_id(&w, "c1").await;
    let (old, _) = seed(&w, &s, conv, "ready", Some("/bin/cat")).await;
    let (pool, jobs, s2) = (w.pool.clone(), w.jobs.clone(), s.clone());
    let alice = w.alice.0;
    let fired = on_ready_call(&w, 3, move || {
        let (pool, jobs, s2) = (pool.clone(), jobs.clone(), s2.clone());
        Box::pin(async move {
            assert!(store::mark_stopping(&pool, old.id, "changed")
                .await
                .unwrap());
            let id = Uuid::new_v4();
            let other = Uuid::new_v4();
            let pod = pod_of(id);
            store::start_row(
                &pool,
                &NewWarm {
                    id,
                    sandbox: &s2.name,
                    principal: alice,
                    conversation_id: conv,
                    task_id: None,
                    pod_name: &pod,
                    fingerprint: &fingerprint(&s2),
                    lifetime: Duration::from_secs(3600),
                },
                Caps {
                    per_principal: 10,
                    task_per_principal: 10,
                    total: 100,
                },
                other,
                Duration::from_secs(3600),
            )
            .await
            .unwrap();
            let entry = SandboxEntry::from_manifest(&manifest(&s2)).unwrap();
            jobs.insert_warm_pod(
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
            store::mark_busy(&pool, id, other, Duration::from_secs(3600))
                .await
                .unwrap();
            store::release(&pool, id, other, None).await.unwrap();
        })
    });
    // `ls` is not in the old row's list: gated, approved, then the row is replaced before the dispatch claims.
    let r = spawn_turn(&w, "c1").await;
    let code = prompt(&w, 1).await;
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(fired.load(Ordering::SeqCst), 1);
    assert_eq!(
        seen(&w, "c1"),
        ("/bin/ls /work".to_string(), false),
        "the approval covers the call whatever pod it ran in"
    );
    let all = rows(&w, "w_fu_seed").await;
    let old_row = all.iter().find(|r| r.0 == "stopping").unwrap();
    assert_eq!(
        old_row.3,
        vec!["/bin/cat".to_string()],
        "the replaced row is untouched"
    );
    let new_row = all.iter().find(|r| r.0 == "ready").unwrap();
    assert_eq!(
        new_row.3,
        vec!["/bin/ls".to_string()],
        "only the row it ran in"
    );
}

#[tokio::test]
async fn a_replacement_row_starts_with_an_empty_approved_list() {
    let s = warm_sb("w_fu_reset", "first_use", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_fu_reset", json!(["cat", "a"])))]),
            done(),
            batch(vec![call("c2", args("w_fu_reset", json!(["cat", "b"])))]),
            done(),
        ],
        vec![s.clone()],
        Opts::default(),
    )
    .await;
    let conv = conv_id(&w, "c1").await;
    let _ = seed(&w, &s, conv, "ready", Some("/bin/cat")).await;
    run(&w).await;
    assert_eq!(prompts(&w), 0, "pre-approved on the seeded row");
    // The pod is replaced (settings change): the new row's list is empty, so the command is gated again.
    sqlx::query("UPDATE sandbox_manifest SET limits = jsonb_set(limits, '{cpu}', '\"2\"') WHERE name = 'w_fu_reset'").execute(&w.pool).await.unwrap();
    let r = spawn_turn(&w, "c1").await;
    let code = prompt(&w, 1).await;
    decide(&w, "c1", &code, Decision::Approve).await;
    finish(r).await;
    assert_eq!(seen(&w, "c2").0, format!("{NOTE}\n/bin/cat b"));
    let live: Vec<_> = rows(&w, "w_fu_reset")
        .await
        .into_iter()
        .filter(|r| r.0 == "ready")
        .collect();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].3, vec!["/bin/cat".to_string()]);
    assert_eq!(live[0].1, 2);
}

// ---------- review fixes ----------

#[tokio::test]
async fn a_forbidden_pod_create_is_the_not_enabled_refusal_and_deletes_the_row_at_once() {
    let w = world(
        vec![
            batch(vec![call("c1", args("w_403", json!(["/bin/cat"])))]),
            done(),
        ],
        vec![warm_sb("w_403", "never", &["/bin/cat"])],
        Opts::default(),
    )
    .await;
    w.jobs.set_warm_start_forbidden(true);
    run(&w).await;
    assert_eq!(
        seen(&w, "c1"),
        (
            "warm sandboxes are not enabled on this install".to_string(),
            true
        )
    );
    assert!(
        rows(&w, "w_403").await.is_empty(),
        "no pod: the row is gone"
    );
    assert_eq!(w.jobs.warm_deletes(), 0);
    assert_eq!(sandbox::warm_stops("w_403", "failed"), 1);
}

#[tokio::test]
async fn a_changed_fingerprint_restarts_inline_even_at_a_per_principal_cap_of_one() {
    let s = warm_sb("w_fp1", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_fp1", json!(["/bin/cat", "a"])))]),
            done(),
            batch(vec![call("c2", args("w_fp1", json!(["/bin/cat", "b"])))]),
            done(),
        ],
        vec![s],
        Opts {
            warm: Some(SandboxWarm {
                enabled: true,
                max_seconds: 3600,
                per_principal: 1,
                total: 50,
                task_max_seconds: 86400,
                task_per_principal: 4,
            }),
            lease: None,
        },
    )
    .await;
    run(&w).await;
    sqlx::query("UPDATE sandbox_manifest SET image = $2 WHERE name = $1")
        .bind("w_fp1")
        .bind(IMAGE.replace("box@", "other@"))
        .execute(&w.pool)
        .await
        .unwrap();
    run(&w).await;
    assert_eq!(
        seen(&w, "c2"),
        (format!("{NOTE}\n/bin/cat b"), false),
        "not refused as too many"
    );
    assert_eq!(w.jobs.warm_pod_names().len(), 1);
    assert_eq!(rows(&w, "w_fp1").await.len(), 1);
}

/// Two calls of one conversation with the sandbox's image changed between them, at a per-principal cap of 1, and the old pod left
/// terminating by its delete (it vanishes after `vanish` existence checks; `None`: it never does).
async fn restart_with_a_terminating_pod(name: &str, vanish: Option<u32>) -> W {
    let s = warm_sb(name, "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args(name, json!(["/bin/cat", "a"])))]),
            done(),
            batch(vec![call("c2", args(name, json!(["/bin/cat", "b"])))]),
            done(),
        ],
        vec![s],
        Opts {
            warm: Some(SandboxWarm {
                enabled: true,
                max_seconds: 3600,
                per_principal: 1,
                total: 50,
                task_max_seconds: 86400,
                task_per_principal: 4,
            }),
            lease: None,
        },
    )
    .await;
    run(&w).await;
    sqlx::query("UPDATE sandbox_manifest SET image = $2 WHERE name = $1")
        .bind(name)
        .bind(IMAGE.replace("box@", "other@"))
        .execute(&w.pool)
        .await
        .unwrap();
    w.jobs.set_warm_delete_leaves_pod(true);
    w.jobs.set_warm_delete_vanishes_after(vanish);
    run(&w).await;
    w
}

#[tokio::test]
async fn a_restart_waits_for_the_terminating_pod_so_the_cap_does_not_refuse_it() {
    let w = restart_with_a_terminating_pod("w_fp2", Some(2)).await;
    assert_eq!(
        seen(&w, "c2"),
        (format!("{NOTE}\n/bin/cat b"), false),
        "the old pod vanished within the window"
    );
    assert_eq!(rows(&w, "w_fp2").await.len(), 1);
    assert_eq!(sandbox::warm_stops("w_fp2", "changed"), 1);
}

#[tokio::test]
async fn a_restart_is_refused_as_too_many_when_the_old_pod_outlives_the_window() {
    let w = restart_with_a_terminating_pod("w_fp3", None).await;
    assert_eq!(
        seen(&w, "c2"),
        ("too many warm sandboxes are running; try again later".to_string(), true)
    );
    let r = rows(&w, "w_fp3").await;
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0].0, "stopping", "the row is kept until the pod is gone");
}

#[tokio::test]
async fn a_row_stopped_during_a_call_cancels_it_through_the_heartbeat() {
    let s = warm_sb("w_hbc", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_hbc", json!(["/bin/cat", "x"])))]),
            done(),
        ],
        vec![s],
        Opts {
            lease: Some(Duration::from_millis(600)),
            ..Opts::default()
        },
    )
    .await;
    let gate = Arc::new(Gate::new());
    w.jobs.set_warm_exec_gate(Some(gate.clone()));
    let conv = conv_id(&w, "c1").await;
    let r = spawn_turn(&w, "c1").await;
    tokio::time::timeout(HANG, async {
        while w.jobs.warm_execs() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    store::erase_conversation(&mut tx, conv).await.unwrap();
    tx.commit().await.unwrap();
    // The gate stays closed: only the heartbeat can end the call.
    finish(r).await;
    assert_eq!(
        seen(&w, "c1"),
        ("the sandbox connection failed".to_string(), true)
    );
    gate.open();
}

#[tokio::test]
async fn more_waiters_than_start_attempts_still_get_the_row_while_it_changes_hands() {
    let s = warm_sb("w_many", "never", &["/bin/cat"]);
    let w = world(
        vec![
            batch(vec![call("c1", args("w_many", json!(["/bin/cat", "x"])))]),
            done(),
        ],
        vec![s.clone()],
        Opts::default(),
    )
    .await;
    let conv = conv_id(&w, "c1").await;
    let (mut cur, mut other) = seed(&w, &s, conv, "busy", None).await;
    let r = spawn_turn(&w, "c1").await;
    // Six hand-overs: each time the waited-for row stops and another busy row takes its place.
    for _ in 0..6 {
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert!(store::mark_stopping(&w.pool, cur.id, "changed")
            .await
            .unwrap());
        let _ = other;
        (cur, other) = seed(&w, &s, conv, "busy", None).await;
    }
    assert!(store::release(&w.pool, cur.id, other, None).await.unwrap());
    finish(r).await;
    assert_eq!(seen(&w, "c1"), ("/bin/cat x".to_string(), false));
}
