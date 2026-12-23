// e2e/tests/task_workspaces.rs
//
// Task-scoped workspaces (docs/specs/2026-12-23-v2-task-workspaces.md): the sibling background runs of one capability (engine) task (started
// one after the other, never concurrently) share a warm sandbox pod and a task volume at /work, nobody else sees them, and both are cleaned
// up when the task ends. The test process plays the engine
// worker of `capability-echo` exactly as e2e/tests/capability_background_runs.rs does (a model turn calls `echo__slow_task` to create the
// PARENT capability task, then the worker starts background agent runs under it through the gateway with the `svc:echo` token). The runs are
// scripted by fake-llm: a run whose task text is `CALL_TOOL:kubeclaw/sandbox_exec:{...}` makes one sandbox call and ends with its result.
//
// Fixture: sandbox `box-task` (`network: none`, `approval: never`, allowlist touch/ls/cat, `warm {idle_seconds: 300, max_seconds: 1800, scope:
// task}`, volume class `e2e-task-work` at /work), the task class `e2e-task-work` (64 MiB, `retain_seconds: 0`), the agent profile `e2e_task_box`
// (tools: exactly `kubeclaw/sandbox_exec`) and the echo capability's `uses.agents` entry for it (ceiling naming the tool, `approvals: true`:
// a run is offered the sandbox tool only with the exact profile item, the opt-in and the user's sandbox grant). The sandbox is seeded straight
// into `sandbox_manifest` like e2e/tests/warm_sandboxes.rs (the admin route requires a digest-pinned image); the class and the profile go
// through the admin CLI. The e2e overlay enables warm sandboxes and managed volumes.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) with images rebuilt from this branch (migration 0123, the
// coordinator, capability-echo's `slow_task`, the fixture image) and `--test-threads=1` (the tests also serialize on a mutex). The idle reap
// and the task-end cleanup wait for the warm sweep (30 s) and the volume sweep (60 s), so this file takes several minutes. Polled waits are
// generous on purpose: the cluster is slow.
mod support;

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use kubeclaw_capability_sdk::{
    AgentRuns, GatewayError, RunView, StartRun, Started, TaskDelegation,
};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "tw-user";
const CHANNEL: &str = "tw-http";
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "tw-admin";
const ADMIN_PW: &str = "tw-admin-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const IMAGE: &str = "tool-sandbox-fixture:e2e";
const SANDBOX: &str = "box-task";
const CLASS: &str = "e2e-task-work";
const PROFILE: &str = "e2e_task_box";
const TOOL: &str = "kubeclaw/sandbox_exec";
const EXT_PREFIX: &str = "tw-";
const KEPT_NOTE: &str =
    "(a new sandbox was started; earlier processes are gone; files in /work are kept)";
/// A run that makes one sandbox call: the pod and PVC start inside the call, which can take a while on a cold node.
const RUN_BUDGET: Duration = Duration::from_secs(240);
/// 300 s idle + two 30 s warm sweep ticks, plus slack for the pod delete on a loaded node.
const IDLE_REAP_BUDGET: Duration = Duration::from_secs(480);
/// How often a test that waits longer than the idle window (300 s) touches its other task's pod so it is not idle-reaped.
const KEEPALIVE_EVERY: Duration = Duration::from_secs(60);
/// Task end: warm sweep (30 s) stops the pod, the volume sweep (60 s) erases the volume; two sweep intervals of each plus slack.
const TASK_END_BUDGET: Duration = Duration::from_secs(360);

/// Removes this suite's pods, rows, tasks, class, sandbox, profile and conversations, pass or fail.
struct Cleanup;

impl Cleanup {
    fn sweep() {
        // Pods first: a PVC in use only terminates once its pods are gone, and a warm row deleted before its pod leaves an orphan.
        let _ = kubectl(&[
            "-n",
            NAMESPACE,
            "delete",
            "pods",
            "-l",
            "kubeclaw.io/warm=true",
            "--grace-period=0",
            "--force",
            "--wait=false",
            "--ignore-not-found",
        ]);
        let channels = format!("'{CHANNEL}'");
        for sql in [
            format!("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:e2e-cleanup', cancel_reason = 'e2e' WHERE external_id LIKE '{EXT_PREFIX}%' AND status = 'running'"),
            format!("DELETE FROM warm_sandbox WHERE sandbox = '{SANDBOX}'"),
            format!("DELETE FROM warm_sandbox_scope WHERE sandbox = '{SANDBOX}'"),
            format!("DELETE FROM managed_volume WHERE class = '{CLASS}'"),
            format!("DELETE FROM task WHERE source = 'agent' AND parent_task_id IN (SELECT id FROM task WHERE external_id LIKE '{EXT_PREFIX}%')"),
            format!("DELETE FROM task WHERE external_id LIKE '{EXT_PREFIX}%'"),
            format!("DELETE FROM conversation WHERE channel_instance_id IN ({channels})"),
            format!("DELETE FROM sandbox_manifest WHERE name = '{SANDBOX}'"),
            format!("DELETE FROM volume_class WHERE name = '{CLASS}'"),
            format!("DELETE FROM agent_profile WHERE name = '{PROFILE}'"),
            format!("DELETE FROM role WHERE name LIKE 'e2e-fixture-sandbox:{SANDBOX}-%' OR name LIKE 'e2e-fixture-volume:{CLASS}-%'"),
            format!("DELETE FROM role_permission WHERE verb = 'invoke' AND resource IN ('sandbox:{SANDBOX}', 'volume:{CLASS}')"),
            format!("DELETE FROM quota_bucket WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("task_workspaces cleanup failed ({sql}): {e:#}");
            }
        }
        let _ = kubectl(&[
            "-n",
            NAMESPACE,
            "delete",
            "pvc",
            "-l",
            "kubeclaw.io/volume=true",
            "--wait=false",
            "--ignore-not-found",
        ]);
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

/// A parent capability task, created through a normal chat turn.
struct Parent {
    ext: String,
    id: String,
}

/// The seeded cluster state of one test. Field order is drop order: the adapter stops before its port-forward, the cleanup runs last.
struct World {
    adapter: ChannelHttpProcess,
    _admin: AdminSession,
    /// `svc:echo`'s service token: the capability's engine worker identity.
    svc_echo: String,
    broker_pf: PortForward,
    _coord_pf: PortForward,
    _credential_file: std::path::PathBuf,
    _cleanup: Cleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
}

fn put_json(admin: &AdminSession, subcommand: &[&str], body: &Value) -> Result<()> {
    let file = std::env::temp_dir().join(format!("{}.json", unique("tw-put")));
    std::fs::write(&file, body.to_string())?;
    let path = file.to_string_lossy().to_string();
    let mut args: Vec<&str> = subcommand.to_vec();
    args.extend(["--file", &path, "--token", &admin.token]);
    let out = run_admin_cli(&admin.binary, &admin.addr, &args, None);
    let _ = std::fs::remove_file(&file);
    let (ok, stdout, stderr) = out?;
    ensure!(ok, "{subcommand:?} {body}: {stderr} {stdout}");
    Ok(())
}

impl World {
    fn new() -> Result<World> {
        ensure_control_plane()?;
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready
        {
            bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
        }
        Cleanup::sweep();
        let cleanup = Cleanup;
        // An earlier run's pods and PVCs may still be terminating: wait until none is listed, so the counts below start from zero.
        wait_until(
            "earlier warm pods and PVCs to disappear",
            Duration::from_secs(120),
            Duration::from_secs(2),
            || {
                let pods = kubectl(&[
                    "-n",
                    NAMESPACE,
                    "get",
                    "pods",
                    "-l",
                    "kubeclaw.io/warm=true",
                    "-o",
                    "name",
                ])?;
                let pvcs = kubectl(&[
                    "-n",
                    NAMESPACE,
                    "get",
                    "pvc",
                    "-l",
                    "kubeclaw.io/volume=true",
                    "-o",
                    "name",
                ])?;
                Ok(if pods.trim().is_empty() && pvcs.trim().is_empty() {
                    Some(())
                } else {
                    None
                })
            },
            || "warm pods or volume PVCs still listed".to_string(),
        )?;
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        background_tasks_configured(&admin)?;
        put_json(
            &admin,
            &["volume", "put"],
            &json!({"name": CLASS, "scope": "task", "size_mib": 64, "retain_seconds": 0, "description": "e2e task workspace"}),
        )?;
        put_json(
            &admin,
            &["agent-profile", "put", PROFILE],
            &json!({
                "description": "e2e task workspace profile",
                "system_prompt": "Run the command you are given with the sandbox tool, then reply with its output.",
                "tools": [TOOL],
                "modes": "both",
            }),
        )?;
        let limits = json!({"timeout_seconds": 30, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262144, "work_mib": 256});
        let commands = json!({"mode": "allowlist", "allow": ["/bin/touch", "/bin/ls", "/bin/cat"]});
        let warm = json!({"idle_seconds": 300, "max_seconds": 1800, "scope": "task"});
        let volumes = json!([{"class": CLASS, "path": "/work"}]);
        let tag = psql_scalar(&format!(
            "INSERT INTO sandbox_manifest (name, image, description, commands, network, credentials, limits, approval, warm, volumes) \
             VALUES ('{SANDBOX}', '{IMAGE}', 'e2e fixture task sandbox', '{commands}'::jsonb, 'none', '{{}}', '{limits}'::jsonb, 'never', '{warm}'::jsonb, '{volumes}'::jsonb)"
        ))?;
        ensure!(
            tag == "INSERT 0 1",
            "seeding sandbox {SANDBOX}: unexpected psql tag {tag:?}"
        );
        // The ceiling names the sandbox tool (the echo manifest is cluster-global, so every test seeds its own) and opts the profile in to
        // approvals (the opt-in a capability-started run needs to be offered the sandbox tool).
        let uses = format!(
            "echo:{}",
            json!({"tasks": true, "agents": [{"profile": PROFILE, "tools": [TOOL], "approvals": true}]})
        );
        let credential = seed_e2e_fixture_with_capability_and(
            CHANNEL,
            USER,
            &[
                "capability:echo",
                "tool:kubeclaw/run_agent",
                &format!("agent:{PROFILE}"),
                &format!("sandbox:{SANDBOX}"),
                &format!("volume:{CLASS}"),
            ],
            &[("echo", ECHO_ENDPOINT, &[])],
            &["--capability-uses", &uses],
        )?;
        let credential_file = write_temp_credential("task-workspaces", &credential);
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(
            &channel_http_binary()?,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            CHANNEL,
            &credential_file,
        )?;
        let svc_echo = mint_service_token(&admin, "echo")?;
        Ok(World {
            adapter,
            _admin: admin,
            svc_echo,
            broker_pf: PortForward::start("broker", 8443)?,
            _coord_pf: coord_pf,
            _credential_file: credential_file,
            _cleanup: cleanup,
            _serial: serial,
        })
    }

    fn gateway_url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/kubeclaw-gateway",
            self.broker_pf.local_port
        )
    }

    /// One model turn of the user in conversation `conv` calling `echo__slow_task`: a running capability task of that conversation exists afterwards.
    fn start_parent(&self, conv: &str) -> Result<Parent> {
        let ext = unique(EXT_PREFIX);
        let reply = self.adapter.say(
            NATIVE_USER,
            conv,
            &format!("CALL_TOOL:echo__slow_task:{{\"external_id\":\"{ext}\",\"deadline_seconds\":3600,\"description\":\"task workspace parent\"}}"),
            &unique("tw-key"),
        )?;
        ensure!(
            reply.contains("started:"),
            "PRECONDITION: capability-echo has no slow_task tool or the coordinator did not register the task (reply: {reply}); \
             rebuild the images and re-apply with `cd e2e && ./cluster-up.sh`"
        );
        let id = psql_scalar(&format!(
            "SELECT id FROM task WHERE capability = 'echo' AND external_id = '{ext}'"
        ))?;
        ensure!(!id.is_empty(), "no task row for external_id {ext}");
        let status = psql_scalar(&format!("SELECT status FROM task WHERE id = '{id}'"))?;
        ensure!(
            status == "running",
            "the parent task should be running: {status:?}"
        );
        Ok(Parent { ext, id })
    }

    fn engine(&self, p: &Parent) -> Engine {
        Engine::new(&self.gateway_url(), &self.svc_echo, &p.ext)
    }

    /// Ends the parent as its engine would (202): the task-end sweeps take over from here.
    fn complete(&self, p: &Parent) -> Result<()> {
        let (status, body) = gateway_post_via_broker(
            self.broker_pf.local_port,
            &format!("/v1/tasks/{}/complete", p.ext),
            &self.svc_echo,
            &json!({"content": [{"type": "text", "text": "engine finished"}], "isError": false}),
        )?;
        ensure!(
            status == 202,
            "completing the parent {}: {status} {body}",
            p.ext
        );
        Ok(())
    }
}

// ---------- the SDK side (async), driven from blocking test code ----------

struct Engine {
    runs: AgentRuns,
    delegation: TaskDelegation,
}

impl Engine {
    fn new(gateway_url: &str, svc_token: &str, ext: &str) -> Engine {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(30))
            .build()
            .expect("an async reqwest client");
        Engine {
            runs: AgentRuns::new(http.clone(), gateway_url),
            delegation: TaskDelegation::new(http, gateway_url, svc_token, ext),
        }
    }

    /// Starts a background run; retries a busy gateway (503) or an in-flight duplicate (409) with the same key.
    async fn start(&self, task: &str, key: &str) -> Result<Started, GatewayError> {
        let req = StartRun {
            profile: PROFILE.to_string(),
            task: task.to_string(),
            idempotency_key: Some(key.to_string()),
            ..StartRun::default()
        };
        let mut attempts = 0;
        loop {
            match self.runs.start(&self.delegation, &req).await {
                Err(GatewayError::Refused {
                    status, ref code, ..
                }) if (status == 503 || code == "request_in_progress") && attempts < 5 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                other => return other,
            }
        }
    }

    /// `get(wait)` until the run is terminal.
    async fn wait_terminal(&self, id: &str) -> Result<RunView> {
        let deadline = Instant::now() + RUN_BUDGET;
        loop {
            let view = self
                .runs
                .get(&self.delegation, id, Some(Duration::from_secs(25)))
                .await?;
            if view.terminal {
                return Ok(view);
            }
            ensure!(
                Instant::now() < deadline,
                "run {id} was not terminal within {RUN_BUDGET:?} (status {})",
                view.status
            );
        }
    }

    /// Keeps this task's pod warm while a long wait goes on: one `ls /work` run at most every `KEEPALIVE_EVERY`.
    fn keep_warm(
        &self,
        rt: &tokio::runtime::Runtime,
        ext: &str,
        last: &mut Instant,
        n: &mut u32,
    ) -> Result<()> {
        if last.elapsed() >= KEEPALIVE_EVERY {
            *n += 1;
            self.sandbox_run(rt, &format!("{ext}:keep{n}"), &["ls", "/work"])?;
            *last = Instant::now();
        }
        Ok(())
    }

    /// One background run that makes a single sandbox call with `argv`; returns its result text once it completed without an error.
    fn sandbox_run(
        &self,
        rt: &tokio::runtime::Runtime,
        key: &str,
        argv: &[&str],
    ) -> Result<String> {
        let task = format!(
            "CALL_TOOL:{TOOL}:{}",
            json!({"sandbox": SANDBOX, "argv": argv})
        );
        let view = rt.block_on(async {
            let started = self.start(&task, key).await?;
            self.wait_terminal(&started.run.id).await
        })?;
        ensure!(
            view.status == "completed" && view.is_error != Some(true),
            "the run {key} ({argv:?}) did not complete cleanly: {view:?}"
        );
        let result = view.result.clone().unwrap_or_default();
        ensure!(
            !result.contains("exit ") && !result.contains("the sandbox is busy") && !result.contains("is busy") && !result.contains("could not") && !result.contains("the task has ended") && !result.contains("volume in use by sandbox") && !result.contains("not offered") && !result.contains("unknown tool") && !result.contains("available only in background runs"),
            "the sandbox call of run {key} ({argv:?}) failed (is the tool offered to the run?): {result:?}"
        );
        Ok(result)
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building the test's tokio runtime")
}

// ---------- cluster and database probes ----------

/// The live (not stopping) warm rows of a scope task: (row id, pod name).
fn task_rows(task_id: &str) -> Result<Vec<(String, String)>> {
    let out = psql_scalar(&format!(
        "SELECT coalesce(string_agg(id::text || ' ' || pod_name, E'\\n'), '') FROM warm_sandbox WHERE sandbox = '{SANDBOX}' AND task_id = '{task_id}' AND state <> 'stopping'"
    ))?;
    Ok(out
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect())
}

/// The live (not erasing) task volumes of a scope task: (row id, PVC name, holder warm id or empty).
fn task_volumes(task_id: &str) -> Result<Vec<(String, String, String)>> {
    let out = psql_scalar(&format!(
        "SELECT coalesce(string_agg(id::text || ' ' || pvc_name || ' ' || coalesce(holder_warm_id::text, 'none'), E'\\n'), '') \
         FROM managed_volume WHERE class = '{CLASS}' AND task_id = '{task_id}' AND state <> 'erasing'"
    ))?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let mut it = l.split(' ');
            Some((
                it.next()?.to_string(),
                it.next()?.to_string(),
                it.next()
                    .filter(|h| *h != "none")
                    .unwrap_or_default()
                    .to_string(),
            ))
        })
        .collect())
}

/// Names of the pods matching `selector` that are not terminating.
fn live_pods(selector: &str) -> Result<Vec<String>> {
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "pods",
        "-l",
        selector,
        "-o",
        "jsonpath={range .items[*]}{.metadata.name}{\" \"}{.metadata.deletionTimestamp}{\"\\n\"}{end}",
    ])?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains(' '))
        .map(str::to_string)
        .collect())
}

/// Names of the task-volume PVCs that are not terminating.
fn live_pvcs() -> Result<Vec<String>> {
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "pvc",
        "-l",
        &format!("kubeclaw.io/volume=true,kubeclaw.io/volume-class={CLASS}"),
        "-o",
        "json",
    ])?;
    let v: Value = serde_json::from_str(&out).with_context(|| format!("kubectl get pvc: {out}"))?;
    Ok(v["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|i| i["metadata"]["deletionTimestamp"].is_null())
        .map(|i| {
            i["metadata"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect())
}

fn pod_present(name: &str) -> Result<bool> {
    Ok(!kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "pod",
        name,
        "--ignore-not-found",
        "-o",
        "name",
    ])?
    .trim()
    .is_empty())
}

fn pvc_present(name: &str) -> Result<bool> {
    Ok(live_pvcs()?.iter().any(|n| n == name))
}

/// The lines of a run result: fake-llm answers a tool result with "tool result received: <content>".
fn result_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| {
            l.strip_prefix("tool result received: ")
                .unwrap_or(l)
                .trim()
                .to_string()
        })
        .collect()
}

fn has_file(result: &str, name: &str) -> bool {
    result_lines(result).iter().any(|l| l == name)
}

// ---------- tests ----------

#[test]
fn sibling_runs_share_a_pod_and_a_volume_and_a_second_task_does_not() -> Result<()> {
    let w = World::new()?;
    let rt = runtime()?;
    // Two engine tasks of one user in ONE conversation: only the task id tells their workspaces apart.
    let conv = unique("tw-conv");
    let a = w.start_parent(&conv)?;
    let b = w.start_parent(&conv)?;
    ensure!(a.id != b.id, "two parents expected");
    let (ea, eb) = (w.engine(&a), w.engine(&b));

    // Run 1 of task A writes a file, run 2 (a sibling) lists it.
    let first = ea.sandbox_run(&rt, &format!("{}:touch", a.ext), &["touch", "/work/marker"])?;
    ensure!(
        !first.contains(KEPT_NOTE),
        "a first start carries no restart note: {first:?}"
    );
    let second = ea.sandbox_run(&rt, &format!("{}:ls", a.ext), &["ls", "/work"])?;
    ensure!(
        has_file(&second, "marker"),
        "the sibling run should see the file the first run wrote: {second:?}"
    );

    // Exactly one pod and one volume for task A, and the pod holds the volume.
    let rows = task_rows(&a.id)?;
    ensure!(
        rows.len() == 1,
        "expected one live warm row for task A: {rows:?}"
    );
    let volumes = task_volumes(&a.id)?;
    ensure!(
        volumes.len() == 1,
        "expected one task volume for task A: {volumes:?}"
    );
    ensure!(
        volumes[0].2 == rows[0].0,
        "the warm row {} should hold the volume: {volumes:?}",
        rows[0].0
    );
    let pods_a = live_pods(&format!(
        "kubeclaw.io/warm=true,kubeclaw.io/warm-id={}",
        rows[0].0
    ))?;
    ensure!(
        pods_a == [rows[0].1.clone()],
        "expected exactly the pod {} for task A: {pods_a:?}",
        rows[0].1
    );
    ensure!(
        live_pods("kubeclaw.io/warm=true")?.len() == 1,
        "one pod in the namespace: {:?}",
        live_pods("kubeclaw.io/warm=true")
    );
    ensure!(
        live_pvcs()? == [volumes[0].1.clone()],
        "one PVC, the volume of task A: {:?}",
        live_pvcs()
    );

    // Task B (same user, same conversation, same sandbox) does not see the file and has its own pod and volume.
    eb.sandbox_run(
        &rt,
        &format!("{}:touch", b.ext),
        &["touch", "/work/marker-b"],
    )?;
    let other = eb.sandbox_run(&rt, &format!("{}:ls", b.ext), &["ls", "/work"])?;
    ensure!(
        has_file(&other, "marker-b") && !has_file(&other, "marker"),
        "task B should list its own file and not task A's: {other:?}"
    );
    let rows_b = task_rows(&b.id)?;
    let volumes_b = task_volumes(&b.id)?;
    ensure!(
        rows_b.len() == 1 && volumes_b.len() == 1,
        "task B should hold one pod row and one volume: {rows_b:?} {volumes_b:?}"
    );
    ensure!(
        rows_b[0].0 != rows[0].0 && rows_b[0].1 != rows[0].1,
        "task B needs its own pod: {rows_b:?} vs {rows:?}"
    );
    ensure!(
        volumes_b[0].1 != volumes[0].1,
        "task B needs its own PVC: {volumes_b:?} vs {volumes:?}"
    );
    ensure!(
        volumes_b[0].2 == rows_b[0].0,
        "task B's pod should hold its own volume: {volumes_b:?} {rows_b:?}"
    );
    // A cold start of B can take minutes: touch A's pod so it is not idle-reaped before the two are counted.
    ea.sandbox_run(&rt, &format!("{}:ls1", a.ext), &["ls", "/work"])?;
    ensure!(
        live_pods("kubeclaw.io/warm=true")?.len() == 2,
        "two tasks, two pods: {:?}",
        live_pods("kubeclaw.io/warm=true")
    );
    ensure!(
        live_pvcs()?.len() == 2,
        "two tasks, two PVCs: {:?}",
        live_pvcs()
    );
    // ...and task A still sees its own file (B's call did not disturb it).
    let again = ea.sandbox_run(&rt, &format!("{}:ls2", a.ext), &["ls", "/work"])?;
    ensure!(
        has_file(&again, "marker"),
        "task A should still see its file: {again:?}"
    );

    w.complete(&a)?;
    w.complete(&b)?;
    Ok(())
}

#[test]
fn an_idle_reap_keeps_the_pvc_and_the_next_call_gets_the_volume_aware_note() -> Result<()> {
    let w = World::new()?;
    let rt = runtime()?;
    let p = w.start_parent(&unique("tw-conv"))?;
    let engine = w.engine(&p);

    engine.sandbox_run(&rt, &format!("{}:touch", p.ext), &["touch", "/work/marker"])?;
    let rows = task_rows(&p.id)?;
    let volumes = task_volumes(&p.id)?;
    ensure!(
        rows.len() == 1 && volumes.len() == 1,
        "one pod row and one volume after the first run: {rows:?} {volumes:?}"
    );
    let (row_id, pod) = rows[0].clone();
    let pvc = volumes[0].1.clone();

    // Idle past 300 s plus a warm sweep tick: the pod is gone, the hold is released, the PVC (and the file on it) stays.
    wait_until(
        "the idle task pod to be reaped",
        IDLE_REAP_BUDGET,
        Duration::from_secs(3),
        || Ok(if pod_present(&pod)? { None } else { Some(()) }),
        || {
            format!("pod {pod} still present; row: {:?}", psql_scalar(&format!("SELECT state || ' ' || coalesce(stop_reason, '') FROM warm_sandbox WHERE id = '{row_id}'")))
        },
    )?;
    ensure!(
        pvc_present(&pvc)?,
        "the PVC {pvc} must survive the idle reap (the parent task is still running)"
    );
    wait_until(
        "the hold to be released",
        Duration::from_secs(120),
        Duration::from_secs(2),
        || {
            Ok(
                if task_volumes(&p.id)?
                    .iter()
                    .any(|v| v.1 == pvc && v.2.is_empty())
                {
                    Some(())
                } else {
                    None
                },
            )
        },
        || format!("{:?}", task_volumes(&p.id)),
    )?;

    // The next call starts a new pod on the same volume: the file is still there and the result says so.
    let next = engine.sandbox_run(&rt, &format!("{}:ls", p.ext), &["ls", "/work"])?;
    ensure!(
        has_file(&next, "marker"),
        "the file written before the reap should still be there: {next:?}"
    );
    ensure!(
        next.contains(KEPT_NOTE),
        "the call after the reap should carry the volume-aware restart note: {next:?}"
    );
    let fresh = task_rows(&p.id)?;
    ensure!(
        fresh.len() == 1 && fresh[0].0 != row_id,
        "a new row should hold the new pod: {fresh:?} (old {row_id})"
    );
    let fresh_volumes = task_volumes(&p.id)?;
    ensure!(
        fresh_volumes.len() == 1 && fresh_volumes[0].1 == pvc,
        "the same PVC should be mounted again: {fresh_volumes:?} (old {pvc})"
    );
    ensure!(
        fresh_volumes[0].2 == fresh[0].0,
        "the new pod should hold the volume: {fresh_volumes:?} {fresh:?}"
    );

    w.complete(&p)?;
    Ok(())
}

#[test]
fn completing_a_task_deletes_its_pod_and_pvc_within_two_sweeps() -> Result<()> {
    let w = World::new()?;
    let rt = runtime()?;
    let conv = unique("tw-conv");
    let a = w.start_parent(&conv)?;
    let b = w.start_parent(&conv)?;
    let (ea, eb) = (w.engine(&a), w.engine(&b));
    ea.sandbox_run(&rt, &format!("{}:touch", a.ext), &["touch", "/work/marker"])?;
    eb.sandbox_run(&rt, &format!("{}:touch", b.ext), &["touch", "/work/marker"])?;
    let rows_a = task_rows(&a.id)?;
    let vols_a = task_volumes(&a.id)?;
    let rows_b = task_rows(&b.id)?;
    let vols_b = task_volumes(&b.id)?;
    ensure!(
        rows_a.len() == 1 && vols_a.len() == 1 && rows_b.len() == 1 && vols_b.len() == 1,
        "one pod and one volume per task: {rows_a:?} {vols_a:?} {rows_b:?} {vols_b:?}"
    );
    let (pod_a, pvc_a) = (rows_a[0].1.clone(), vols_a[0].1.clone());
    let (pod_b, pvc_b) = (rows_b[0].1.clone(), vols_b[0].1.clone());
    ensure!(
        pod_present(&pod_a)?
            && pvc_present(&pvc_a)?
            && pod_present(&pod_b)?
            && pvc_present(&pvc_b)?,
        "both tasks should have a live pod and PVC"
    );

    // Task A ends: its pod goes (warm sweep), then its volume (volume sweep; retain 0), with no further call.
    w.complete(&a)?;
    // The waits below outlast the idle window: keep task B's pod warm so only task A's end is what they observe.
    let (mut last, mut n) = (Instant::now(), 0u32);
    wait_until(
        "task A's pod and PVC to be deleted",
        TASK_END_BUDGET,
        Duration::from_secs(3),
        || {
            eb.keep_warm(&rt, &b.ext, &mut last, &mut n)?;
            Ok(if !pod_present(&pod_a)? && !pvc_present(&pvc_a)? {
                Some(())
            } else {
                None
            })
        },
        || {
            format!(
                "pod {pod_a} present: {:?}; pvc {pvc_a} present: {:?}; warm rows: {:?}; volumes: {:?}",
                pod_present(&pod_a),
                pvc_present(&pvc_a),
                psql_scalar(&format!("SELECT string_agg(state || ' ' || coalesce(stop_reason, ''), ', ') FROM warm_sandbox WHERE task_id = '{}'", a.id)),
                psql_scalar(&format!("SELECT string_agg(state || ' ' || coalesce(stop_reason, ''), ', ') FROM managed_volume WHERE task_id = '{}'", a.id)),
            )
        },
    )?;
    wait_until(
        "task A's rows to be gone",
        Duration::from_secs(120),
        Duration::from_secs(3),
        || {
            eb.keep_warm(&rt, &b.ext, &mut last, &mut n)?;
            Ok(
                if task_rows(&a.id)?.is_empty() && task_volumes(&a.id)?.is_empty() {
                    Some(())
                } else {
                    None
                },
            )
        },
        || format!("{:?} {:?}", task_rows(&a.id), task_volumes(&a.id)),
    )?;

    // Task B is untouched while it runs: pod, volume, hold and file.
    ensure!(
        pod_present(&pod_b)? && pvc_present(&pvc_b)?,
        "task B's pod and PVC must survive task A's end"
    );
    let still_b = task_volumes(&b.id)?;
    ensure!(
        still_b.len() == 1 && still_b[0].1 == pvc_b && still_b[0].2 == rows_b[0].0,
        "task B keeps its volume and its hold: {still_b:?}"
    );
    let listing = eb.sandbox_run(&rt, &format!("{}:ls", b.ext), &["ls", "/work"])?;
    ensure!(
        has_file(&listing, "marker"),
        "task B should still see its file: {listing:?}"
    );

    // Task B ends too, and its workspace follows.
    w.complete(&b)?;
    wait_until(
        "task B's pod and PVC to be deleted",
        TASK_END_BUDGET,
        Duration::from_secs(3),
        || {
            Ok(if !pod_present(&pod_b)? && !pvc_present(&pvc_b)? {
                Some(())
            } else {
                None
            })
        },
        || {
            format!(
                "pod {pod_b} present: {:?}; pvc {pvc_b} present: {:?}",
                pod_present(&pod_b),
                pvc_present(&pvc_b)
            )
        },
    )?;
    Ok(())
}
