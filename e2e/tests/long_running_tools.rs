// e2e/tests/long_running_tools.rs
//
// Long-running capability tools (docs/specs/2026-12-24-v2-long-running-tools.md section 11.3). The test process plays the engine worker of
// `capability-echo`: a model turn calls `echo__slow_task` (the parent capability task), the worker starts background agent runs under it
// through the gateway (SDK `AgentRuns`), and each run's script calls `echo__slow_progress`, an echo tool that answers after `seconds`
// seconds and streams one `notifications/progress` per second as server-sent events.
//
//   1. `echo` is registered with `tool_timeouts: {slow_progress: 200}`; the coordinator overlay sets
//      `KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS=300` (the PUT would warn "above the operator ceiling" otherwise).
//   2. A run calls `slow_progress` for 130 s, above the 120 s default: it must complete, and while it runs the gateway run view must show a
//      `progress` note (`slow_progress: tick <n>` or `slow_progress: <n> of <total>`).
//   3. A second run is cancelled in the middle of the call: the capability must receive `notifications/cancelled` with the reason
//      `turn cancelled` (the drop path), which echo records and returns through its `cancel_events` tool.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) with the images rebuilt from this branch (the coordinator and
// capability-echo's `slow_progress` / `cancel_events`) and the overlay applied. About three minutes: every wait is a generous poll.
mod support;

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use kubeclaw_capability_sdk::{AgentRuns, RunView, StartRun, TaskDelegation};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "lrt-alice";
const CHANNEL: &str = "lrt-alice-http";
/// The channel-native identity the fixture links to every seeded user (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "lrt-admin";
const ADMIN_PW: &str = "lrt-admin-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const PROFILE: &str = "general";
const TOOL: &str = "echo__slow_progress";
/// Every parent external id of this suite starts with this (the cleanup keys on it).
const EXT_PREFIX: &str = "lrt-";
/// Longer than the 120 s default call timeout, shorter than the 200 s declared one.
const SLOW_SECONDS: u64 = 130;
/// One wait for a state change; the cluster is slow, so this is generous.
const BUDGET: Duration = Duration::from_secs(180);
/// A whole slow run: the call itself, the model turns around it and the start-up.
const RUN_BUDGET: Duration = Duration::from_secs(420);

/// Removes this suite's tasks and conversations, pass or fail (children first, then parents, then conversations).
struct Cleanup;

impl Cleanup {
    fn sweep() {
        for sql in [
            format!("DELETE FROM task WHERE source = 'agent' AND parent_task_id IN (SELECT id FROM task WHERE external_id LIKE '{EXT_PREFIX}%')"),
            format!("DELETE FROM task WHERE external_id LIKE '{EXT_PREFIX}%'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM quota_bucket WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("long_running_tools cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

/// Takes `tool_timeouts` off the stored `echo` manifest again, so later files see the manifest they expect.
struct RestoreManifest {
    addr: String,
    token: String,
}

impl Drop for RestoreManifest {
    fn drop(&mut self) {
        if let Err(e) = put_echo(&self.addr, &self.token, None) {
            eprintln!("long_running_tools: restoring the echo manifest failed: {e:#}");
        }
    }
}

/// GETs the stored `echo` manifest, sets (or removes) `tool_timeouts` and PUTs it back; returns the PUT's `warnings`.
fn put_echo(addr: &str, token: &str, tool_timeouts: Option<Value>) -> Result<Vec<String>> {
    let http = reqwest::blocking::Client::new();
    let url = format!("{addr}/admin/registry/capabilities/echo");
    let r = http
        .get(&url)
        .bearer_auth(token)
        .timeout(Duration::from_secs(30))
        .send()
        .context("GET echo manifest")?;
    ensure!(
        r.status().is_success(),
        "GET echo manifest: HTTP {}",
        r.status()
    );
    let mut manifest: Value = r.json().context("echo manifest body")?;
    let obj = manifest
        .as_object_mut()
        .context("the echo manifest is not an object")?;
    // `health` is a read-only view member; the PUT refuses unknown members.
    obj.remove("health");
    match tool_timeouts {
        Some(t) => obj.insert("tool_timeouts".into(), t),
        None => obj.remove("tool_timeouts"),
    };
    let r = http
        .put(&url)
        .bearer_auth(token)
        .json(&manifest)
        .timeout(Duration::from_secs(30))
        .send()
        .context("PUT echo manifest")?;
    let status = r.status().as_u16();
    let body: Value = r.json().unwrap_or(Value::Null);
    ensure!(
        status == 200 || status == 201,
        "PUT echo manifest: HTTP {status} {body}"
    );
    Ok(body["warnings"]
        .as_array()
        .map(|w| {
            w.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default())
}

/// The seeded cluster state of the test. Field order is drop order: the adapter stops before its port-forwards, the cleanup runs last.
struct World {
    // FIRST on purpose: fields drop in declaration order, and the restore PUT needs the admin port-forward (inside `_admin`) still open,
    // on a pass and on a panic alike. Declared after `_admin` it would run against a closed forward and leave `tool_timeouts` on echo.
    _restore: RestoreManifest,
    adapter: ChannelHttpProcess,
    _credential_file: std::path::PathBuf,
    _admin: AdminSession,
    /// `svc:echo`'s service token: the capability's engine worker identity.
    svc_echo: String,
    broker_pf: PortForward,
    _coord_pf: PortForward,
    _cleanup: Cleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
}

/// A parent capability task, created through a normal chat turn.
struct Parent {
    ext: String,
}

impl World {
    fn new() -> Result<World> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready
        {
            bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
        }
        Cleanup::sweep();
        let cleanup = Cleanup;
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        background_tasks_configured(&admin)?;
        // The ceiling lets the run reach exactly the slow tool.
        let uses = format!(
            "echo:{}",
            json!({"tasks": true, "agents": [{"profile": PROFILE, "tools": [TOOL]}]})
        );
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let binary = channel_http_binary()?;
        let credential = seed_e2e_fixture_with_capability_and(
            CHANNEL,
            USER,
            &[
                "capability:echo",
                "tool:kubeclaw/run_agent",
                "agent:general",
            ],
            &[("echo", ECHO_ENDPOINT, &[])],
            &["--capability-uses", &uses],
        )?;
        let credential_file = write_temp_credential("lrt-alice", &credential);
        let adapter = ChannelHttpProcess::start(
            &binary,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            CHANNEL,
            &credential_file,
        )?;
        // The registration comes after the seed (which writes the manifest) and is undone when the world drops.
        let restore = RestoreManifest {
            addr: admin.addr.clone(),
            token: admin.token.clone(),
        };
        let warnings = put_echo(
            &admin.addr,
            &admin.token,
            Some(json!({"slow_progress": 200})),
        )?;
        ensure!(
            !warnings.iter().any(|w| w.contains("above the operator ceiling")),
            "the coordinator's KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS is below 200: the e2e overlay was not applied ({warnings:?}); \
             re-apply it with `cd e2e && ./cluster-up.sh`"
        );
        // The precondition of the whole file: the listing the PUT was checked against contains `slow_progress` (the images carry the
        // tool). Without it the warning below would appear and a slow call would still pass on a stale manifest.
        ensure!(
            !warnings.iter().any(|w| w.contains("names a tool the last listing does not contain")),
            "the last tool listing of echo has no slow_progress: the capability-echo image was not rebuilt from this branch ({warnings:?})"
        );
        let svc_echo = mint_service_token(&admin, "echo")?;
        Ok(World {
            _restore: restore,
            adapter,
            _credential_file: credential_file,
            _admin: admin,
            svc_echo,
            broker_pf: PortForward::start("broker", 8443)?,
            _coord_pf: coord_pf,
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

    /// One model turn calling `echo__slow_task`: the parent task row exists afterwards, running.
    fn start_parent(&self, label: &str) -> Result<Parent> {
        let ext = unique(&format!("{EXT_PREFIX}{label}"));
        let reply = self.adapter.say(
            NATIVE_USER,
            &unique("lrt-conv"),
            &format!("CALL_TOOL:echo__slow_task:{{\"external_id\":\"{ext}\",\"deadline_seconds\":3600,\"description\":\"long running tools parent\"}}"),
            &unique("lrt-key"),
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
        Ok(Parent { ext })
    }

    /// The `{request_id, reason}` entries echo recorded for `notifications/cancelled`, read through a model turn calling `cancel_events`.
    fn cancel_events(&self) -> Result<Vec<Value>> {
        let reply = self.adapter.say(
            NATIVE_USER,
            &unique("lrt-conv"),
            "CALL_TOOL:echo__cancel_events:{}",
            &unique("lrt-key"),
        )?;
        let (start, end) = (reply.find('['), reply.rfind(']'));
        let (Some(s), Some(e)) = (start, end) else {
            bail!("the cancel_events reply carries no JSON list (is capability-echo rebuilt?): {reply}");
        };
        let list: Value = serde_json::from_str(&reply[s..=e])
            .with_context(|| format!("cancel_events list in {reply}"))?;
        Ok(list.as_array().cloned().unwrap_or_default())
    }
}

/// The count of recorded cancels carrying the drop-path reason.
fn turn_cancelled(events: &[Value]) -> usize {
    events
        .iter()
        .filter(|e| e["reason"] == "turn cancelled")
        .count()
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building the worker's tokio runtime")
}

/// A task delegation and the run client of ONE parent task, as the capability's engine would hold them.
struct Engine {
    runs: AgentRuns,
    delegation: TaskDelegation,
}

impl Engine {
    fn new(gateway_url: &str, svc_token: &str, ext: &str) -> Engine {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(60))
            .build()
            .expect("an async reqwest client");
        Engine {
            runs: AgentRuns::new(http.clone(), gateway_url),
            delegation: TaskDelegation::new(http, gateway_url, svc_token, ext),
        }
    }

    /// Starts a background run calling the slow tool; retries a busy gateway with the same key.
    async fn start_slow(&self, key: &str) -> Result<String> {
        let req = StartRun {
            profile: PROFILE.to_string(),
            task: format!("CALL_TOOL:{TOOL}:{{\"seconds\":{SLOW_SECONDS}}}"),
            idempotency_key: Some(key.to_string()),
            deadline_seconds: Some(900),
            ..StartRun::default()
        };
        for attempt in 0..6 {
            match self.runs.start(&self.delegation, &req).await {
                Ok(s) => return Ok(s.run.id),
                Err(e) if attempt < 5 => {
                    eprintln!("long_running_tools: start retry after {e:?}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                Err(e) => return Err(anyhow::anyhow!("starting the slow run: {e:?}")),
            }
        }
        unreachable!("the loop returns on its last attempt")
    }

    async fn view(&self, id: &str) -> Result<RunView> {
        self.runs
            .get(&self.delegation, id, None)
            .await
            .map_err(|e| anyhow::anyhow!("GET run {id}: {e:?}"))
    }

    /// Polls the run view until it carries a `progress` note while the run is not terminal; returns the view.
    async fn wait_progress(&self, id: &str) -> Result<RunView> {
        let deadline = Instant::now() + BUDGET;
        loop {
            let v = self.view(id).await?;
            if !v.terminal && v.extra.get("progress").is_some_and(|p| !p.is_null()) {
                return Ok(v);
            }
            ensure!(
                !v.terminal,
                "run {id} ended ({}) before it showed a progress note: {:?}",
                v.status,
                v.extra.get("progress")
            );
            ensure!(
                Instant::now() < deadline,
                "run {id} showed no progress note within {BUDGET:?} (status {})",
                v.status
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    async fn wait_terminal(&self, id: &str, budget: Duration) -> Result<RunView> {
        let deadline = Instant::now() + budget;
        loop {
            let v = self.view(id).await?;
            if v.terminal {
                return Ok(v);
            }
            ensure!(
                Instant::now() < deadline,
                "run {id} was not terminal within {budget:?} (status {})",
                v.status
            );
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }
}

/// The note text a progress member must carry: `<tool>: <message>` for this tool (echo's `message` is `tick <n>`).
fn check_progress_shape(v: &RunView) -> Result<()> {
    let p = &v.extra["progress"];
    let note = p["note"]
        .as_str()
        .context("progress.note is not a string")?;
    ensure!(
        note.starts_with("slow_progress: "),
        "the progress note names the tool: {note:?}"
    );
    ensure!(
        note.chars().count() <= 200,
        "a progress note is at most 200 characters: {note:?}"
    );
    let at = p["at"].as_str().context("progress.at is not a string")?;
    ensure!(at.contains('T'), "progress.at is an RFC 3339 time: {at:?}");
    Ok(())
}

/// A capability-started run calls `slow_progress` for 130 s (above the 120 s default call timeout, below the declared 200 s): the run completes,
/// its gateway view shows a progress note while the call is in flight, and a second run cancelled in the middle of the call leaves the
/// capability a `notifications/cancelled` with the drop-path reason.
#[test]
fn slow_capability_tool_in_a_capability_started_run() -> Result<()> {
    let w = World::new()?;
    let rt = runtime()?;

    // ---- the run that outlasts the default timeout ----
    let parent = w.start_parent("slow")?;
    let engine = Engine::new(&w.gateway_url(), &w.svc_echo, &parent.ext);
    let started_at = Instant::now();
    let run_id = rt.block_on(engine.start_slow(&format!("{}:slow", parent.ext)))?;
    let during = rt.block_on(engine.wait_progress(&run_id))?;
    check_progress_shape(&during).context("the run view while the call is in flight")?;
    let done = rt.block_on(engine.wait_terminal(&run_id, RUN_BUDGET))?;
    ensure!(
        done.status == "completed",
        "the 130 s call must complete, not time out at 120 s: {done:?}"
    );
    ensure!(
        done.is_error != Some(true),
        "the run ended in error: {done:?}"
    );
    // A tool timeout is an isError tool result and the run still ends `completed`: the result must carry the tool's own answer.
    let result = done.result.as_deref().unwrap_or("");
    ensure!(
        result.contains(&format!("slept {SLOW_SECONDS} s")),
        "the run result does not carry the tool's answer: {result:?}"
    );
    ensure!(
        !result.contains("timeout"),
        "the run result mentions a timeout: {result:?}"
    );
    ensure!(
        started_at.elapsed() >= Duration::from_secs(SLOW_SECONDS),
        "the run ended after {:?}, before the tool's {SLOW_SECONDS} s could have passed",
        started_at.elapsed()
    );

    // ---- the run cancelled in the middle of the call ----
    let before = turn_cancelled(&w.cancel_events()?);
    let parent2 = w.start_parent("cancel")?;
    let engine2 = Engine::new(&w.gateway_url(), &w.svc_echo, &parent2.ext);
    let run2 = rt.block_on(engine2.start_slow(&format!("{}:cancel", parent2.ext)))?;
    // A progress note proves the call reached the capability and is in flight.
    rt.block_on(engine2.wait_progress(&run2))?;
    let cancelled = rt
        .block_on(engine2.runs.cancel(&engine2.delegation, &run2))
        .map_err(|e| anyhow::anyhow!("cancelling the run: {e:?}"))?;
    ensure!(
        !cancelled.already_ended,
        "the run had already ended: {:?}",
        cancelled.run
    );
    let end = rt.block_on(engine2.wait_terminal(&run2, BUDGET))?;
    ensure!(
        end.status == "cancelled",
        "the cancelled run ends cancelled: {end:?}"
    );
    // The cancel reaches the capability after the run ends (a short best-effort POST): poll for it.
    let seen = wait_until(
        "the capability to receive notifications/cancelled (reason turn cancelled)",
        BUDGET,
        Duration::from_secs(5),
        || {
            let n = turn_cancelled(&w.cancel_events()?);
            Ok((n > before).then_some(n))
        },
        || "no new `turn cancelled` entry in echo's cancel_events".to_string(),
    )?;
    ensure!(seen > before);
    Ok(())
}
