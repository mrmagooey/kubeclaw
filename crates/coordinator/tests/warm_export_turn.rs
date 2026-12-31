//! Run file export in the warm dispatch (docs/specs/2026-12-30-v2-run-file-export.md 7, 8.1, 8.3, 8.4, 10.3): `/work/out` is cleared
//! before each command and moved to the export store after it. Real `run_turn`, real Postgres, the Fake runner's pods and the in-memory
//! export store.

mod common;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{done, grant_both, insert_channel, insert_user, result_text, rich_deps, turn_ctx};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::export::memory::MemoryStore;
use kubeclaw_coordinator::export::{ExportConfig, Exports};
use kubeclaw_coordinator::fake_sync::Gate;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::turn::control::{SandboxWarm, TurnControl};
use kubeclaw_coordinator::turn::sandbox::SANDBOX_EXEC_TOOL;
use kubeclaw_coordinator::turn::{OutboundRich, TurnContext, TurnKind};
use kubeclaw_coordinator::{run_turn, FakeCapability, OutboundSink, RouteOutcome, TurnDeps};
use kubeclaw_store::run_export::{self as rx, Anchor, ExportCaps, NewExport, Reserved};
use kubeclaw_store::sandbox::SandboxManifest;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

const CHAN: &str = "chan-1";
const HANG: Duration = Duration::from_secs(60);
const IMAGE: &str =
    "registry.example/box@sha256:0000000000000000000000000000000000000000000000000000000000000000";
const CLEAR_REFUSAL: &str = "the sandbox could not prepare /work/out; try again";
const KEEP: &str = "it will be deleted before the next command in this sandbox";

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
    llm: Arc<FakeLlm>,
    deps: Arc<TurnDeps>,
    store: Arc<MemoryStore>,
    exports: Arc<Exports>,
}

fn config() -> ExportConfig {
    ExportConfig {
        endpoint: "https://s3.example.com".into(),
        region: "r".into(),
        bucket: "b".into(),
        prefix: "pre".into(),
        access_key_id: "k".into(),
        secret_access_key: "s".into(),
        file_max_bytes: 64 << 20,
        task_max_bytes: 1 << 30,
        principal_max_bytes: 0,
        total_max_bytes: 0,
        retain: Duration::from_secs(3600),
    }
}

struct Opts {
    config: ExportConfig,
    /// The background (warm) lease; `None` = the default.
    lease: Option<Duration>,
    /// The sandbox's `limits.timeout_seconds`.
    timeout_seconds: u32,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            config: config(),
            lease: None,
            timeout_seconds: 60,
        }
    }
}

/// One model turn per call id: it calls `sandbox`, then answers.
fn script(calls: &[(&str, &str)]) -> Vec<Vec<StreamEvent>> {
    calls
        .iter()
        .flat_map(|(id, sandbox)| [batch(id, sandbox), done()])
        .collect()
}

fn batch(id: &str, sandbox: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall {
            id: id.into(),
            name: SANDBOX_EXEC_TOOL.into(),
            arguments: json!({"sandbox": sandbox, "argv": ["/bin/echo", "x"]}),
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ]
}

async fn world(script: Vec<Vec<StreamEvent>>, opts: Opts) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    for (name, export) in [("box", true), ("noexport", false)] {
        kubeclaw_store::sandbox::put(
            &pool,
            &SandboxManifest {
                name: name.into(),
                image: IMAGE.into(),
                description: format!("the {name} sandbox"),
                commands: json!({"mode": "allowlist", "allow": ["/bin/echo"]}),
                network: "none".into(),
                credentials: vec![],
                runtime_class: None,
                limits: json!({"timeout_seconds": opts.timeout_seconds, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256}),
                approval: "never".into(),
                warm: Some(json!({"idle_seconds": 900, "max_seconds": 3600})),
                run_as: None,
                volumes: vec![],
                export,
            },
        )
        .await
        .unwrap();
        grant_both(&pool, &alice, CHAN, &format!("sandbox:{name}")).await;
    }
    let jobs = Arc::new(FakeJobRunner::new(HashMap::new()));
    let llm = Arc::new(FakeLlm::scripted(script));
    let cap = FakeCapability::new(vec![], HashMap::<String, CallResult>::new());
    let mut d = rich_deps(pool.clone(), llm.clone(), Arc::new(cap), Arc::new(Sink));
    d.jobs = jobs.clone();
    if let Some(agent_run_lease) = opts.lease {
        d.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
            agent_run_lease,
            ..Default::default()
        }));
    }
    let store = Arc::new(MemoryStore::new());
    let exports = Exports::new(opts.config, store.clone());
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
            .with_exports(Some(exports.clone())),
    );
    W {
        pool,
        _g: g,
        alice,
        jobs,
        llm,
        deps: Arc::new(d),
        store,
        exports,
    }
}

/// A live turn's context in conversation `c1`.
async fn live(w: &W) -> TurnContext {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    ctx.native_identity = Some("alice-native".into());
    ctx.kind = TurnKind::Inbound;
    ctx
}

/// A run's context in conversation `c1`.
async fn run_ctx(w: &W, run: Uuid, scope_task: Option<Uuid>) -> TurnContext {
    let mut ctx = live(w).await;
    ctx.kind = TurnKind::AgentRun {
        run,
        user_present: true,
        depth: 0,
        nest: false,
        scope_task,
        budget_root: None,
    };
    ctx
}

/// A running task of alice on conversation `c1` with `source` (`capability` tasks belong to the capability `echo`).
async fn running_task(w: &W, source: &str) -> Uuid {
    let conv = live(w).await.conversation.0;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
         conversation_id, origin_turn_id, description, deadline_at) \
         VALUES ($1, $6, 'echo', $2, $2, $3, $4, 'c1', $5, 't0', 'a task', now() + interval '2 hours')",
    )
    .bind(id)
    .bind(match source {
        "agent" => format!("agent:{id}"),
        _ => format!("ext-{id}"),
    })
    .bind(w.alice.0)
    .bind(CHAN)
    .bind(conv)
    .bind(source)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

/// A running foreground run of alice with no task (`started_via` NULL: a model's subagent).
async fn foreground_run(w: &W) -> Uuid {
    let conv = live(w).await.conversation.0;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, parent_turn_id, \
         parent_tool_use_id, status, profile_snapshot, effective_tools, task_text) \
         VALUES ($1, 'general', 'foreground', $2, $3, $4, 'c1', 't', 'u', 'running', '{}', '[]', '')",
    )
    .bind(id)
    .bind(w.alice.0)
    .bind(conv)
    .bind(CHAN)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

async fn run_in(w: &W, ctx: TurnContext) {
    tokio::time::timeout(HANG, run_turn(&w.deps, ctx, Some("go".into()), Vec::new()))
        .await
        .expect("the turn hung")
        .expect("run_turn");
}

fn spawn_in(w: &W, ctx: TurnContext) -> tokio::task::JoinHandle<anyhow::Result<RouteOutcome>> {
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

/// The note lines of a result (the lines in brackets).
fn notes(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| l.starts_with('['))
        .map(str::to_string)
        .collect()
}

/// The pod every call so far ran in (one pod per world here).
fn pod(w: &W) -> String {
    w.jobs.warm_call_log()[0].0.clone()
}

fn ops(w: &W) -> Vec<&'static str> {
    w.jobs
        .warm_call_log()
        .into_iter()
        .map(|(_, op)| op)
        .collect()
}

#[derive(Debug, sqlx::FromRow)]
struct Row {
    id: Uuid,
    anchor_task: Option<Uuid>,
    anchor_run: Option<Uuid>,
    anchor_turn: Option<String>,
    capability: Option<String>,
    principal: Uuid,
    run_id: Option<Uuid>,
    path: String,
    size: i64,
    sha256: Option<Vec<u8>>,
    object_key: String,
    state: String,
}

async fn exports(w: &W) -> Vec<Row> {
    sqlx::query_as(
        "SELECT id, anchor_task, anchor_run, anchor_turn, capability, principal, run_id, path, size, sha256, object_key, state \
         FROM run_export ORDER BY path",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

fn exported_line(r: &Row) -> String {
    format!(
        "[exported out/{}: {} bytes, sha256 {}, export {}]",
        r.path,
        r.size,
        hex::encode(r.sha256.as_ref().unwrap()),
        r.id
    )
}

fn not_line(path: &str, why: &str) -> String {
    format!("[not exported out/{path}: {why}; {KEEP}]")
}

fn files(list: &[(&str, &[u8])]) -> Vec<(String, Vec<u8>)> {
    list.iter()
        .map(|(p, b)| (p.to_string(), b.to_vec()))
        .collect()
}

/// Runs one live call on `box` that leaves `out` in `/work/out`; returns the result text.
async fn one_call(w: &W, out: &[(&str, &[u8])]) -> String {
    w.jobs.script_exec_out(files(out));
    run_in(w, live(w).await).await;
    seen(w, "c1")
}

// ---------- clear before ----------

#[tokio::test]
async fn clear_runs_before_every_command_and_not_on_an_opted_out_sandbox() {
    let w = world(
        script(&[
            ("c1", "box"),
            ("c2", "box"),
            ("c3", "noexport"),
            ("c4", "noexport"),
        ]),
        Opts::default(),
    )
    .await;
    for _ in 0..4 {
        run_in(&w, live(&w).await).await;
    }
    let log = w.jobs.warm_call_log();
    let (exporting, opted_out): (Vec<_>, Vec<_>) = log.iter().partition(|(p, _)| *p == log[0].0);
    let ops = |v: &[&(String, &'static str)]| v.iter().map(|(_, o)| *o).collect::<Vec<_>>();
    assert_eq!(
        ops(&exporting),
        ["clear", "exec", "list", "clear", "exec", "list"]
    );
    assert_eq!(ops(&opted_out), ["exec", "exec"], "no clear and no list");
    assert_eq!(seen(&w, "c1"), "/bin/echo x", "nothing to export: no note");
    assert!(w.store.calls().is_empty());
    let desc = |name: &str| {
        let d = w.llm.requests()[0]
            .tools
            .iter()
            .find(|t| t.name == SANDBOX_EXEC_TOOL)
            .unwrap()
            .description
            .clone();
        d.lines()
            .find(|l| l.starts_with(&format!("- {name} ")))
            .unwrap()
            .to_string()
    };
    assert!(desc("box").contains("/work/out/ is emptied before each command"));
    assert!(!desc("noexport").contains("/work/out"));
}

#[tokio::test]
async fn a_failed_clear_refuses_the_call_and_stops_the_row() {
    for fail in ["connection", "clear_failed", "out_cross_mount"] {
        let w = world(script(&[("c1", "box")]), Opts::default()).await;
        match fail {
            "connection" => w.jobs.fail_next_out("clear"),
            code => w.jobs.error_next_out("clear", code),
        }
        w.jobs.script_exec_out(files(&[("a", b"a")]));
        run_in(&w, live(&w).await).await;
        assert_eq!(seen(&w, "c1"), CLEAR_REFUSAL, "{fail}");
        assert_eq!(ops(&w), ["clear"], "{fail}: the command never ran");
        let live_rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM warm_sandbox WHERE state <> 'stopping'")
                .fetch_one(&w.pool)
                .await
                .unwrap();
        assert_eq!(live_rows, 0, "{fail}: the row was stopped");
        assert_eq!(w.jobs.warm_deletes(), 1, "{fail}: the pod is replaced");
        assert!(exports(&w).await.is_empty());
    }
}

// ---------- anchors ----------

#[tokio::test]
async fn a_turn_file_is_exported_under_the_turn_with_no_capability() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    w.jobs.script_exec_out(files(&[("r p/é.txt", b"hello")]));
    let ctx = live(&w).await;
    let turn = ctx.turn_id.0.clone();
    run_in(&w, ctx).await;
    let rows = exports(&w).await;
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert_eq!(r.anchor_turn.as_deref(), Some(turn.as_str()));
    assert_eq!(
        (r.anchor_task, r.anchor_run, &r.capability, r.run_id),
        (None, None, &None, None)
    );
    assert_eq!(
        (r.state.as_str(), r.size, r.principal),
        ("ready", 5, w.alice.0)
    );
    assert_eq!(r.sha256.as_deref(), Some(&Sha256::digest(b"hello")[..]));
    assert_eq!(w.store.objects()[&r.object_key], b"hello");
    assert!(
        !r.object_key.contains(&turn),
        "the turn id is hashed in the key"
    );
    let text = seen(&w, "c1");
    assert_eq!(text, format!("/bin/echo x\n{}", exported_line(r)));
    assert!(
        w.jobs.out_files(&pod(&w)).is_empty(),
        "the file was removed"
    );
    assert_eq!(
        ops(&w),
        ["clear", "exec", "list", "read", "remove"],
        "moved before the release"
    );
    let moving: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT moving_until FROM warm_sandbox")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(moving, None, "the release clears moving_until");
}

#[tokio::test]
async fn a_capability_run_exports_under_its_scope_task_with_its_capability() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    let task = running_task(&w, "capability").await;
    let run = Uuid::new_v4();
    w.jobs.script_exec_out(files(&[("a.bin", b"abc")]));
    run_in(&w, run_ctx(&w, run, Some(task)).await).await;
    let rows = exports(&w).await;
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert_eq!(
        (r.anchor_task, r.anchor_run, r.anchor_turn.as_deref()),
        (Some(task), None, None)
    );
    assert_eq!(
        (r.capability.as_deref(), r.run_id, r.state.as_str()),
        (Some("echo"), Some(run), "ready")
    );
    assert!(r.object_key.starts_with(&format!("pre/task/{task}/")));
    assert_eq!(notes(&seen(&w, "c1")), [exported_line(r)]);
}

#[tokio::test]
async fn a_model_started_run_exports_with_no_capability() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    let task = running_task(&w, "agent").await;
    let run = Uuid::new_v4();
    w.jobs.script_exec_out(files(&[("a.bin", b"abc")]));
    run_in(&w, run_ctx(&w, run, Some(task)).await).await;
    let rows = exports(&w).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0].anchor_task,
            rows[0].capability.as_deref(),
            rows[0].run_id
        ),
        (Some(task), None, Some(run))
    );
}

#[tokio::test]
async fn a_foreground_run_without_a_task_exports_under_the_run() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    let run = foreground_run(&w).await;
    w.jobs.script_exec_out(files(&[("a.bin", b"abc")]));
    run_in(&w, run_ctx(&w, run, None).await).await;
    let rows = exports(&w).await;
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert_eq!(
        (
            r.anchor_task,
            r.anchor_run,
            r.capability.as_deref(),
            r.run_id
        ),
        (None, Some(run), None, Some(run))
    );
    assert!(r.object_key.starts_with(&format!("pre/run/{run}/")));
    assert_eq!(r.state, "ready");
}

#[tokio::test]
async fn a_leftover_from_one_call_is_never_exported_by_the_next() {
    let mut cfg = config();
    cfg.file_max_bytes = 10;
    let w = world(
        script(&[("c1", "box"), ("c2", "box")]),
        Opts {
            config: cfg,
            ..Opts::default()
        },
    )
    .await;
    let text = one_call(&w, &[("big.bin", &[7u8; 20])]).await;
    assert_eq!(
        notes(&text),
        [not_line(
            "big.bin",
            "larger than the per-file limit of 10 bytes"
        )]
    );
    assert_eq!(w.jobs.out_files(&pod(&w)).len(), 1, "the file stays");
    // The next call on the same conversation pod is a capability's run: its clear deletes the leftover before its command.
    let task = running_task(&w, "capability").await;
    run_in(&w, run_ctx(&w, Uuid::new_v4(), Some(task)).await).await;
    assert_eq!(seen(&w, "c2"), "/bin/echo x", "nothing exported, no note");
    assert!(exports(&w).await.is_empty());
    assert!(w.store.objects().is_empty());
    assert!(
        w.jobs.out_files(&pod(&w)).is_empty(),
        "the leftover is gone"
    );
    assert_eq!(w.jobs.warm_starts(), 1, "one shared pod");
}

// ---------- caps and limits ----------

/// Reserves `size` bytes for `principal` under a turn anchor of its own (uncapped).
async fn seed_bytes(w: &W, principal: Uuid, size: i64) {
    let (id, anchor) = (
        Uuid::new_v4(),
        Anchor::Turn(format!("seed-{}", Uuid::new_v4())),
    );
    let key = format!("seed/{id}");
    let r = rx::reserve(
        &w.pool,
        &NewExport {
            id,
            anchor: &anchor,
            principal,
            conversation_id: None,
            run_id: None,
            sandbox: "box",
            path: "seed",
            size,
            object_key: &key,
        },
        ExportCaps {
            anchor_bytes: i64::MAX,
            principal_bytes: 0,
            total_bytes: 0,
        },
    )
    .await
    .unwrap();
    assert!(matches!(r, Reserved::Ok { .. }));
}

#[tokio::test]
async fn every_cap_refuses_with_its_reason_and_later_files_are_still_tried() {
    let mut cfg = config();
    (
        cfg.file_max_bytes,
        cfg.task_max_bytes,
        cfg.principal_max_bytes,
        cfg.total_max_bytes,
    ) = (100, 150, 300, 500);
    let w = world(
        script(&[("c1", "box")]),
        Opts {
            config: cfg,
            ..Opts::default()
        },
    )
    .await;
    seed_bytes(&w, w.alice.0, 190).await;
    let bob = insert_user(&w.pool, "bob").await;
    seed_bytes(&w, bob.0, 205).await;
    let text = one_call(
        &w,
        &[
            ("1-big", &[1u8; 101]),
            ("2-ok", &[2u8; 100]),
            ("3-anchor", &[3u8; 60]),
            ("4-principal", &[4u8; 20]),
            ("5-total", &[5u8; 10]),
            ("6-fits", &[6u8; 5]),
        ],
    )
    .await;
    let rows: Vec<Row> = exports(&w)
        .await
        .into_iter()
        .filter(|r| r.path != "seed")
        .collect();
    assert_eq!(
        rows.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
        ["2-ok", "6-fits"]
    );
    assert_eq!(
        notes(&text),
        [
            not_line("1-big", "larger than the per-file limit of 100 bytes"),
            exported_line(&rows[0]),
            not_line("3-anchor", "the task's export limit is reached"),
            not_line("4-principal", "the user's export storage is full"),
            not_line("5-total", "export storage is full"),
            exported_line(&rows[1]),
        ]
    );
    let left: Vec<String> = w.jobs.out_files(&pod(&w)).into_keys().collect();
    assert_eq!(left, ["1-big", "3-anchor", "4-principal", "5-total"]);
}

#[tokio::test]
async fn refused_entries_are_named_in_path_order() {
    let w = world(script(&[("c1", "box"), ("c2", "box")]), Opts::default()).await;
    // A first call so the pod exists; the second call's command leaves entries the executor refuses (added while it runs, after
    // its clear).
    run_in(&w, live(&w).await).await;
    let p = pod(&w);
    let gate = Arc::new(Gate::new());
    w.jobs.set_warm_exec_gate(Some(gate.clone()));
    w.jobs.script_exec_out(files(&[("c.txt", b"c")]));
    let h = spawn_in(&w, live(&w).await);
    until("the second command", || async { w.jobs.warm_execs() == 2 }).await;
    w.jobs.put_out_refused(&p, "b-link", "not_regular");
    w.jobs.put_out_refused(&p, "d/e/f/g/h/i/j/k/l", "too_deep");
    w.jobs.put_out_refused(&p, "a\u{1}name", "bad_name");
    gate.open();
    finish(h).await;
    let rows = exports(&w).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        notes(&seen(&w, "c2")),
        [
            not_line("a\u{fffd}name", "the name is not allowed"),
            not_line("b-link", "not a regular file"),
            exported_line(&rows[0]),
            not_line("d/e/f/g/h/i/j/k/l", "the name is not allowed"),
        ]
    );
}

#[tokio::test]
async fn more_than_64_files_notes_the_rest() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    let names: Vec<String> = (0..70).map(|i| format!("f{i:02}")).collect();
    let list: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"z"[..])).collect();
    let text = one_call(&w, &list).await;
    let rows = exports(&w).await;
    assert_eq!(rows.len(), 64);
    assert!(rows.iter().all(|r| r.state == "ready"));
    let n = notes(&text);
    assert_eq!(n.len(), 65);
    assert_eq!(
        n[64],
        "[6 more file(s) in /work/out were not exported (at most 64 per call); they will be deleted before the next command in this \
         sandbox]"
    );
    assert_eq!(
        w.jobs.out_files(&pod(&w)).into_keys().collect::<Vec<_>>(),
        ["f64", "f65", "f66", "f67", "f68", "f69"]
    );
}

// ---------- failures ----------

#[tokio::test]
async fn a_file_changed_after_read_keeps_the_export_and_says_so() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    w.jobs.fail_next_out("remove");
    let text = one_call(&w, &[("a.txt", b"abc")]).await;
    let rows = exports(&w).await;
    assert_eq!((rows.len(), rows[0].state.as_str()), (1, "ready"));
    let line = exported_line(&rows[0]);
    assert_eq!(
        notes(&text),
        [format!(
            "{}; the file was changed after it was read; {KEEP}]",
            line.trim_end_matches(']')
        )]
    );
    assert_eq!(w.jobs.out_files(&pod(&w)).len(), 1, "the file stays");
}

#[tokio::test]
async fn a_short_stream_aborts_and_leaves_no_row() {
    type Script = fn(&FakeJobRunner);
    let cases: [(&str, Script, &str); 5] = [
        (
            "short",
            |j| j.short_next_read(2),
            "the file changed while it was read",
        ),
        (
            "short, exit ok",
            |j| j.short_next_read_exit_ok(2),
            "the file changed while it was read",
        ),
        (
            "long",
            |j| j.long_next_read(3),
            "the file changed while it was read",
        ),
        (
            "mismatch",
            |j| j.mismatch_next_read(),
            "the file changed while it was read",
        ),
        (
            "connection",
            |j| j.fail_next_out("read"),
            "the transfer failed",
        ),
    ];
    for (name, arm, why) in cases {
        let w = world(script(&[("c1", "box")]), Opts::default()).await;
        arm(&w.jobs);
        let text = one_call(&w, &[("a.txt", b"hello")]).await;
        assert_eq!(notes(&text), [not_line("a.txt", why)], "{name}");
        assert!(
            text.starts_with("/bin/echo x\n"),
            "{name}: the output is intact"
        );
        assert!(exports(&w).await.is_empty(), "{name}: no row");
        assert!(w.store.objects().is_empty(), "{name}: no object");
        assert_eq!(w.store.open_uploads(), 0, "{name}");
        assert_eq!(
            w.jobs.out_files(&pod(&w)).len(),
            1,
            "{name}: the file stays"
        );
    }
}

#[tokio::test]
async fn a_large_short_stream_aborts_its_multipart_upload() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    w.jobs.short_next_read(9 << 20);
    let big = vec![1u8; 10 << 20];
    let text = one_call(&w, &[("big", &big)]).await;
    assert_eq!(
        notes(&text),
        [not_line("big", "the file changed while it was read")]
    );
    assert!(exports(&w).await.is_empty());
    assert_eq!(w.store.open_uploads(), 0);
    assert_eq!(w.store.calls(), ["create", "part", "abort", "delete"]);
}

#[tokio::test]
async fn a_failing_store_call_aborts_and_later_files_are_still_tried() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    w.store.fail_next("put");
    let text = one_call(&w, &[("a", b"a"), ("b", b"b")]).await;
    let rows = exports(&w).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        notes(&text),
        [
            not_line("a", "the transfer failed"),
            exported_line(&rows[0])
        ]
    );
    assert_eq!(w.store.objects().len(), 1);
}

#[tokio::test]
async fn a_listing_error_notes_that_out_could_not_be_read() {
    for fail in ["connection", "out_not_directory"] {
        let w = world(script(&[("c1", "box")]), Opts::default()).await;
        match fail {
            "connection" => w.jobs.fail_next_out("list"),
            code => w.jobs.error_next_out("list", code),
        }
        let text = one_call(&w, &[("a", b"a")]).await;
        assert_eq!(
            notes(&text),
            ["[/work/out could not be read; nothing was exported, and it will be cleared before the next command in this sandbox]"],
            "{fail}"
        );
        assert!(exports(&w).await.is_empty());
    }
}

#[tokio::test]
async fn a_stalled_read_fails_the_transfer() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    w.jobs.stall_next_read(1);
    let text = one_call(&w, &[("a", b"abc")]).await;
    assert_eq!(notes(&text), [not_line("a", "the transfer failed")]);
    assert!(exports(&w).await.is_empty());
    assert!(w.store.objects().is_empty());
}

#[tokio::test]
async fn an_unavailable_store_notes_every_file_and_the_call_succeeds() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    w.exports.set_available(false);
    let text = one_call(&w, &[("a", b"a"), ("b", b"b")]).await;
    assert_eq!(
        text,
        format!(
            "/bin/echo x\n{}\n{}",
            not_line("a", "export storage is unavailable"),
            not_line("b", "export storage is unavailable")
        )
    );
    assert!(w.store.calls().is_empty(), "no store call");
    assert!(exports(&w).await.is_empty());
    assert_eq!(w.jobs.out_files(&pod(&w)).len(), 2);
}

/// Waits until `check` holds (polling), or panics.
async fn until<F, Fut>(what: &str, check: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(HANG, async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} never happened"));
}

fn reads(w: &W) -> usize {
    ops(w).iter().filter(|o| **o == "read").count()
}

#[tokio::test]
async fn a_commit_against_an_erasing_row_deletes_the_object() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    let gate = Arc::new(Gate::new());
    w.jobs.out_read_gate(Some(gate.clone()));
    w.jobs.script_exec_out(files(&[("a", b"abc")]));
    let h = spawn_in(&w, live(&w).await);
    until("the read", || async { reads(&w) == 1 }).await;
    let id = exports(&w).await[0].id;
    assert!(rx::mark_erasing(&w.pool, id).await.unwrap());
    gate.open();
    finish(h).await;
    assert_eq!(
        notes(&seen(&w, "c1")),
        [not_line("a", "the transfer failed")]
    );
    assert!(w.store.objects().is_empty(), "the object was deleted");
    assert_eq!(
        exports(&w).await[0].state,
        "erasing",
        "the row is the sweep's"
    );
    assert_eq!(w.jobs.out_files(&pod(&w)).len(), 1);
}

#[tokio::test]
async fn a_heartbeat_stop_mid_move_aborts_and_keeps_committed_exports() {
    let w = world(
        script(&[("c1", "box")]),
        Opts {
            lease: Some(Duration::from_millis(300)),
            ..Opts::default()
        },
    )
    .await;
    let first = Arc::new(Gate::new());
    w.jobs.out_read_gate(Some(first.clone()));
    w.jobs.script_exec_out(files(&[("a", b"aa"), ("b", b"bb")]));
    let h = spawn_in(&w, live(&w).await);
    until("the first read", || async { reads(&w) == 1 }).await;
    let second = Arc::new(Gate::new());
    w.jobs.out_read_gate(Some(second.clone()));
    first.open();
    until("the second read", || async { reads(&w) == 2 }).await;
    let row: Uuid = sqlx::query_scalar("SELECT id FROM warm_sandbox")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(
        kubeclaw_store::warm_sandbox::mark_stopping(&w.pool, row, "erased")
            .await
            .unwrap()
    );
    finish(h).await;
    second.open();
    assert_eq!(seen(&w, "c1"), "the sandbox connection failed");
    let rows = exports(&w).await;
    assert_eq!(rows.len(), 1, "the file in flight left no row");
    assert_eq!(
        (rows[0].path.as_str(), rows[0].state.as_str()),
        ("a", "ready")
    );
    assert_eq!(w.store.objects().len(), 1, "the committed export stays");
}

#[tokio::test]
async fn a_waiter_keeps_waiting_while_the_holder_moves() {
    // A one-second call timeout: the waiter's own busy-wait budget is one second.
    let w = world(
        vec![batch("c1", "box"), batch("c2", "box"), done(), done()],
        Opts {
            timeout_seconds: 1,
            ..Opts::default()
        },
    )
    .await;
    let gate = Arc::new(Gate::new());
    w.jobs.out_read_gate(Some(gate.clone()));
    w.jobs.script_exec_out(files(&[("a", b"abc")]));
    let holder = spawn_in(&w, live(&w).await);
    until("the holder's read", || async { reads(&w) == 1 }).await;
    let moving: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT moving_until FROM warm_sandbox")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(moving.unwrap() > chrono::Utc::now() + chrono::Duration::seconds(600));
    let waiter = spawn_in(&w, live(&w).await);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(
        !waiter.is_finished(),
        "the waiter is not refused while the holder moves"
    );
    assert_eq!(w.jobs.warm_execs(), 1);
    gate.open();
    finish(holder).await;
    finish(waiter).await;
    assert_eq!(
        seen(&w, "c2"),
        "/bin/echo x",
        "the waiter ran after the release"
    );
    assert_eq!(w.jobs.warm_execs(), 2);
}

// ---------- audit and bytes ----------

#[tokio::test]
async fn the_write_audit_row_carries_no_path() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    let ctx = live(&w).await;
    let turn = ctx.turn_id.0.clone();
    w.jobs
        .script_exec_out(files(&[("secret-name.txt", b"abc")]));
    run_in(&w, ctx).await;
    let r = &exports(&w).await[0];
    let audit: Vec<(Uuid, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT principal, verb, verdict, reason, via FROM authz_audit WHERE resource = $1",
    )
    .bind(format!("export:{}", r.id))
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(audit.len(), 1);
    let (principal, verb, verdict, reason, via) = &audit[0];
    assert_eq!(
        (*principal, verb.as_str(), verdict.as_str(), via.as_deref()),
        (w.alice.0, "write", "allow", Some("tool:sandbox_exec"))
    );
    let detail: Value = serde_json::from_str(reason).unwrap();
    assert_eq!(
        detail,
        json!({"turn_id": turn, "anchor": {"turn": turn}, "size": 3, "sha256": hex::encode(Sha256::digest(b"abc"))})
    );
    assert!(!reason.contains("secret-name"));
}

#[tokio::test]
async fn no_bytes_reach_the_database() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    let marker: String = (0..32)
        .map(|_| char::from(b'a' + rand::random::<u8>() % 26))
        .collect();
    let mut body: Vec<u8> = (0..(1 << 20)).map(|_| rand::random::<u8>()).collect();
    body[4096..4096 + 32].copy_from_slice(marker.as_bytes());
    let text = one_call(&w, &[("m.bin", &body)]).await;
    let r = &exports(&w).await[0];
    assert_eq!(w.store.objects()[&r.object_key], body);
    assert_eq!(text, format!("/bin/echo x\n{}", exported_line(r)));
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE'",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert!(tables.iter().any(|t| t == "run_export"));
    let needles = [marker.clone(), hex::encode(marker.as_bytes())];
    let mut scanned = BTreeMap::new();
    for t in &tables {
        let rows: Vec<String> =
            sqlx::query_scalar(&format!(r#"SELECT row_to_json(x)::text FROM "{t}" x"#))
                .fetch_all(&w.pool)
                .await
                .unwrap();
        for row in &rows {
            for n in &needles {
                assert!(!row.contains(n.as_str()), "the marker is in {t}: {row}");
            }
        }
        scanned.insert(t.clone(), rows.len());
    }
    assert!(scanned["run_export"] >= 1 && scanned["authz_audit"] >= 1);
}

// ---------- undo failures, lost commits, listing limits ----------

#[tokio::test]
async fn an_undo_that_fails_keeps_the_row_for_the_sweep() {
    // A refused abort of a multipart upload: the row keeps its upload id and stays counted.
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    w.jobs.short_next_read(9 << 20);
    w.store.fail_next("abort");
    let big = vec![1u8; 10 << 20];
    let text = one_call(&w, &[("big", &big)]).await;
    assert_eq!(
        notes(&text),
        [not_line("big", "the file changed while it was read")]
    );
    let rows = exports(&w).await;
    assert_eq!(rows.len(), 1, "the row stays for the sweep");
    assert_eq!(rows[0].state, "uploading");
    let upload_id: Option<String> =
        sqlx::query_scalar("SELECT upload_id FROM run_export WHERE id = $1")
            .bind(rows[0].id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(upload_id.is_some());
    assert_eq!(w.store.open_uploads(), 1);
    assert_eq!(w.jobs.out_files(&pod(&w)).len(), 1, "the file stays");

    // A failed put whose delete fails too: the row keeps its object key.
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    w.store.fail_next("put");
    w.store.fail_next("delete");
    let text = one_call(&w, &[("a", b"abc")]).await;
    assert_eq!(notes(&text), [not_line("a", "the transfer failed")]);
    let rows = exports(&w).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, "uploading");
    assert!(rows[0].object_key.starts_with("pre/turn/"));
}

#[tokio::test]
async fn a_complete_whose_answer_was_lost_is_deleted_or_kept_for_the_sweep() {
    // The complete took effect but its answer was lost: the undo aborts (a no-op) and deletes the object, then the row goes.
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    w.store.lose_next_complete();
    let big = vec![1u8; 10 << 20];
    let text = one_call(&w, &[("big", &big)]).await;
    assert_eq!(notes(&text), [not_line("big", "the transfer failed")]);
    assert!(
        w.store.objects().is_empty(),
        "the completed object was deleted"
    );
    assert!(exports(&w).await.is_empty(), "the row was released");

    // The delete fails too: the row stays `uploading` for the sweep, with the object.
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    w.store.lose_next_complete();
    w.store.fail_next("delete");
    let text = one_call(&w, &[("big", &big)]).await;
    assert_eq!(notes(&text), [not_line("big", "the transfer failed")]);
    let rows = exports(&w).await;
    assert_eq!((rows.len(), rows[0].state.as_str()), (1, "uploading"));
    assert_eq!(w.store.objects().len(), 1);
}

#[tokio::test]
async fn a_full_body_with_a_failed_status_is_a_change() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    w.jobs.fail_next_read_after_body();
    let text = one_call(&w, &[("a", b"abc")]).await;
    assert_eq!(
        notes(&text),
        [not_line("a", "the file changed while it was read")]
    );
    assert!(w.store.objects().is_empty(), "the object was deleted");
    assert!(exports(&w).await.is_empty(), "the row was released");
    assert_eq!(w.jobs.out_files(&pod(&w)).len(), 1);

    // The delete fails: the row stays for the sweep with the object.
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    w.jobs.fail_next_read_after_body();
    w.store.fail_next("delete");
    let text = one_call(&w, &[("a", b"abc")]).await;
    assert_eq!(
        notes(&text),
        [not_line("a", "the file changed while it was read")]
    );
    let rows = exports(&w).await;
    assert_eq!((rows.len(), rows[0].state.as_str()), (1, "uploading"));
    assert_eq!(w.store.objects().len(), 1);
}

#[tokio::test]
async fn a_commit_error_leaves_the_upload_for_the_sweep() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    sqlx::query(
        "CREATE FUNCTION refuse_ready() RETURNS trigger AS $$ BEGIN \
         IF NEW.state = 'ready' THEN RAISE EXCEPTION 'injected commit failure'; END IF; RETURN NEW; END $$ LANGUAGE plpgsql",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER refuse_ready BEFORE UPDATE ON run_export FOR EACH ROW EXECUTE FUNCTION refuse_ready()")
        .execute(&w.pool)
        .await
        .unwrap();
    let text = one_call(&w, &[("a", b"abc")]).await;
    assert_eq!(notes(&text), [not_line("a", "the transfer failed")]);
    let rows = exports(&w).await;
    assert_eq!((rows.len(), rows[0].state.as_str()), (1, "uploading"));
    assert_eq!(
        w.store.objects()[&rows[0].object_key],
        b"abc",
        "nothing is deleted on a guess"
    );
    assert_eq!(w.jobs.out_files(&pod(&w)).len(), 1);
}

#[tokio::test]
async fn a_listing_that_stopped_at_its_limit_says_so() {
    let w = world(script(&[("c1", "box")]), Opts::default()).await;
    w.jobs.set_out_more(true);
    let text = one_call(&w, &[("a", b"a")]).await;
    let rows = exports(&w).await;
    assert_eq!(
        notes(&text),
        [
            exported_line(&rows[0]),
            "[/work/out held more entries than could be listed; those were not exported and will be deleted before the next command \
             in this sandbox]"
                .to_string(),
        ]
    );
}

#[tokio::test]
async fn refused_entries_past_64_are_counted_in_one_line() {
    let w = world(script(&[("c1", "box"), ("c2", "box")]), Opts::default()).await;
    run_in(&w, live(&w).await).await;
    let p = pod(&w);
    let gate = Arc::new(Gate::new());
    w.jobs.set_warm_exec_gate(Some(gate.clone()));
    let h = spawn_in(&w, live(&w).await);
    until("the second command", || async { w.jobs.warm_execs() == 2 }).await;
    for i in 0..70 {
        w.jobs
            .put_out_refused(&p, &format!("link{i:02}"), "not_regular");
    }
    gate.open();
    finish(h).await;
    let n = notes(&seen(&w, "c2"));
    assert_eq!(n.len(), 65);
    assert_eq!(n[63], not_line("link63", "not a regular file"));
    assert_eq!(
        n[64],
        "[6 more entries in /work/out were not exported (not regular files or names that are not allowed); they will be deleted \
         before the next command in this sandbox]"
    );
}
