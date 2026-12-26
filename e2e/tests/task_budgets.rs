// e2e/tests/task_budgets.rs
//
// Task budgets and the configurable running-task cap (docs/specs/2026-12-26-v2-task-budgets.md section 9.3, TQ1 to TQ28). The harness is the
// one of capability_background_runs.rs: the test process plays the engine worker of `capability-echo` (a chat turn calls `echo__slow_task`,
// which creates the PARENT capability task; the worker holds the CLI-minted `svc:echo` token, asks the gateway for a task delegation and starts
// background agent runs under that task through the broker's `/kubeclaw-gateway` route).
//
// fake-llm reports `usage.input_tokens` as the message count plus every `PAD_TOKENS:<n>` directive of the user messages, and one output
// token; a run's task text that starts with `PAD_TOKENS:1000` therefore makes every model call of that run cost about 1000 tokens, which
// makes the ceilings below independent of how many model calls one run takes. The manifest of `echo` carries `uses.task_budget` (and
// `uses.llm` where a test calls `/v1/messages` itself) through `--capability-uses`; it is cluster-global, so every test seeds its own.
//
// `the_per_user_cap_follows_the_variable` SETS `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL=3` on the coordinator Deployment for its duration
// (`kubectl set env` plus a rollout, pinned to the e2e context, before any port-forward to the coordinator is opened) and puts the previous
// value back when it ends, pass or fail (`CapGuard`, whose restore refuses to run unless the context is a dedicated e2e cluster). A value
// of 3 that is already set changes nothing and restores nothing. The other four tests run under whatever cap the cluster has (the
// default, 20, when unset): they hold at most two running tasks of one user.
//
// A test needs a reachable e2e cluster: `World::new` and `CapGuard::set` fail (naming the missing cluster) before they change anything when
// kubectl, the deployments or the signing key cannot be reached, so no test touches a cluster it does not own.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) with the images rebuilt from this branch (migration 0128, the
// coordinator, the broker, capability-echo's `budget` argument) and `--test-threads=1` (the tests also serialize on a mutex).
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use kubeclaw_capability_sdk::{AgentRuns, GatewayError, RunView, StartRun, TaskDelegation};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

/// (username, channel instance id) of the two users: two seeds, two adapters, two conversations.
const ALICE: (&str, &str) = ("tbg-alice", "tbg-alice-http");
const BOB: (&str, &str) = ("tbg-bob", "tbg-bob-http");
/// The channel-native identity the fixture links to every seeded user (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const ADMIN: &str = "tbg-admin";
const ADMIN_PW: &str = "tbg-admin-password-1";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const PROFILE: &str = "general";
/// Every parent external id of this suite starts with this (the cleanup keys on it).
const EXT_PREFIX: &str = "tbg-";
const BUDGET: Duration = Duration::from_secs(120);
/// The model the e2e gateway serves through fake-llm.
const MODEL: &str = "claude-3-5-sonnet-fake";
/// Each model call of a run (or message call) that starts with this costs about this many tokens.
const PAD: &str = "PAD_TOKENS:1000";
const TOKENS_TEXT: &str = "task budget reached (tokens); the task can make no more model calls";
const CAP_VAR: &str = "KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL";

/// Removes this suite's tasks and conversations, pass or fail. Children first (they reference the parent), then parents, then conversations.
struct Cleanup;

impl Cleanup {
    fn sweep() {
        if let Err(e) = assert_e2e_cluster() {
            panic!("task_budgets cleanup refused: {e:#}");
        }
        let channels = format!("'{}', '{}'", ALICE.1, BOB.1);
        let users = format!("'{}', '{}'", ALICE.0, BOB.0);
        for sql in [
            format!(
                "DELETE FROM task WHERE source = 'agent' AND parent_task_id IN (SELECT id FROM task WHERE external_id LIKE '{EXT_PREFIX}%')"
            ),
            format!("DELETE FROM task WHERE external_id LIKE '{EXT_PREFIX}%'"),
            format!("DELETE FROM conversation WHERE channel_instance_id IN ({channels})"),
            format!("DELETE FROM quota_bucket WHERE principal IN (SELECT id FROM \"user\" WHERE username IN ({users}))"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("task_budgets cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

/// One seeded user with its own channel instance and adapter process.
struct Seat {
    user: &'static str,
    adapter: ChannelHttpProcess,
    _credential_file: std::path::PathBuf,
}

/// A parent capability task, created through a normal chat turn.
struct Parent {
    ext: String,
    id: String,
}

/// The seeded cluster state of one test. Field order is drop order: adapters stop before their port-forwards, and the cleanup runs last.
struct World {
    seats: Vec<Seat>,
    admin: AdminSession,
    /// `svc:echo`'s service token: the capability's engine worker identity.
    svc_echo: String,
    broker_pf: PortForward,
    _coord_pf: PortForward,
    _cleanup: Cleanup,
    _serial: Option<std::sync::MutexGuard<'static, ()>>,
}

/// `echo`'s `uses`: tasks, the `general` agent ceiling, the model route when `llm`, and the manifest task budget when given.
fn echo_uses(task_budget: Option<Value>, llm: bool) -> String {
    let mut uses = json!({"tasks": true, "agents": [{"profile": PROFILE, "tools": ["http_get"]}]});
    if llm {
        uses["llm"] = json!(true);
    }
    if let Some(b) = task_budget {
        uses["task_budget"] = b;
    }
    format!("echo:{uses}")
}

impl World {
    /// Seeds one user per entry of `users` and starts an adapter for each.
    fn new(users: &[(&'static str, &'static str)], uses: &str) -> Result<World> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        World::new_locked(users, uses, Some(serial))
    }

    /// As `new`, for a test that already holds the file's lock (it changed the coordinator before seeding).
    fn new_locked(
        users: &[(&'static str, &'static str)],
        uses: &str,
        serial: Option<std::sync::MutexGuard<'static, ()>>,
    ) -> Result<World> {
        let _ring = shared_ring();
        if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready
        {
            bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
        }
        Cleanup::sweep();
        let cleanup = Cleanup;
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        background_tasks_configured(&admin)?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let binary = channel_http_binary()?;
        let mut seats = Vec::new();
        for (user, channel) in users {
            let credential = seed_e2e_fixture_with_capability_and(
                channel,
                user,
                &[
                    "capability:echo",
                    "tool:kubeclaw/run_agent",
                    "agent:general",
                    "tool:http_get",
                    "llm:messages",
                ],
                &[("echo", ECHO_ENDPOINT, &[])],
                &[
                    "--capability-uses",
                    uses,
                    "--register-tool",
                    "http_get:tool-http-get:e2e:echo-passthrough",
                    "--grant-tool",
                    "http_get",
                ],
            )?;
            let credential_file = write_temp_credential(&format!("tbg-{user}"), &credential);
            let adapter = ChannelHttpProcess::start(
                &binary,
                &format!("http://127.0.0.1:{}", coord_pf.local_port),
                channel,
                &credential_file,
            )?;
            seats.push(Seat {
                user,
                adapter,
                _credential_file: credential_file,
            });
        }
        let svc_echo = mint_service_token(&admin, "echo")?;
        Ok(World {
            seats,
            admin,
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

    /// The `CALL_TOOL` text of one `echo__slow_task` turn.
    fn slow_task_call(ext: &str, budget: Option<&Value>) -> String {
        let mut args =
            json!({"external_id": ext, "deadline_seconds": 3600, "description": "tbg parent"});
        if let Some(b) = budget {
            args["budget"] = b.clone();
        }
        format!("CALL_TOOL:echo__slow_task:{args}")
    }

    /// One model turn of seat `i` calling `echo__slow_task` (with the optional metadata `budget`): the parent task row exists afterwards,
    /// running, a capability task of that user.
    fn start_parent(&self, i: usize, budget: Option<&Value>) -> Result<Parent> {
        let seat = &self.seats[i];
        let ext = unique(&format!(
            "{EXT_PREFIX}{}",
            seat.user.trim_start_matches("tbg-")
        ));
        let conv = unique("tbg-conv");
        let reply = seat.adapter.say(
            NATIVE_USER,
            &conv,
            &Self::slow_task_call(&ext, budget),
            &unique("tbg-key"),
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
        let row = psql_scalar(&format!(
            "SELECT source || '|' || status FROM task WHERE id = '{id}'"
        ))?;
        ensure!(row == "capability|running", "the parent task row: {row}");
        Ok(Parent { ext, id })
    }

    /// The engine worker's gateway client for one parent.
    fn engine(&self, p: &Parent) -> Engine {
        Engine::new(&self.gateway_url(), &self.svc_echo, &p.ext)
    }

    /// The admin object of a task (`GET /admin/tasks/:id`): carries `budget` and `spent`.
    fn task_view(&self, p: &Parent) -> Result<Value> {
        self.admin.json(&["task", "get", &p.id])
    }

    /// Waits until the task's recorded spend (tokens) is at least `at_least` and returns the view.
    fn wait_spent(&self, p: &Parent, at_least: i64) -> Result<Value> {
        wait_for(
            "the counter of the task to reach the expected spend",
            || format!("{:?}", self.task_view(p).map(|v| v["spent"].clone())),
            || {
                let v = self.task_view(p)?;
                Ok((v["spent"]["tokens"].as_i64().unwrap_or(0) >= at_least).then_some(v))
            },
        )
    }

    /// Completes the parent through the gateway (202).
    fn complete(&self, p: &Parent) -> Result<()> {
        let (status, body) = gateway_post_via_broker(
            self.broker_pf.local_port,
            &format!("/v1/tasks/{}/complete", p.ext),
            &self.svc_echo,
            &json!({"content": [{"type": "text", "text": "tbg engine finished"}], "isError": false}),
        )?;
        ensure!(
            status == 202,
            "completing the parent {}: {status} {body}",
            p.ext
        );
        Ok(())
    }
}

fn wait_for<T>(
    what: &str,
    describe: impl Fn() -> String,
    probe: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    wait_until(what, BUDGET, Duration::from_millis(500), probe, describe)
}

fn sql(q: &str) -> Result<String> {
    psql_scalar(q)
}

// ---------- the SDK side (async), driven from blocking test code ----------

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
            .timeout(Duration::from_secs(30))
            .build()
            .expect("an async reqwest client");
        Engine {
            runs: AgentRuns::new(http.clone(), gateway_url),
            delegation: TaskDelegation::new(http, gateway_url, svc_token, ext),
        }
    }

    /// Starts a background run; retries a busy gateway (503) or an in-flight duplicate (409) with the same key.
    async fn start(&self, task: &str, key: &str) -> Result<RunView, GatewayError> {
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
                Ok(started) => return Ok(started.run),
                Err(e) => return Err(e),
            }
        }
    }

    /// `get(wait)` until the run is terminal.
    async fn wait_terminal(&self, id: &str) -> Result<RunView> {
        let deadline = std::time::Instant::now() + BUDGET;
        loop {
            let view = self
                .runs
                .get(&self.delegation, id, Some(Duration::from_secs(25)))
                .await?;
            if view.terminal {
                return Ok(view);
            }
            ensure!(
                std::time::Instant::now() < deadline,
                "run {id} was not terminal within {BUDGET:?} (status {})",
                view.status
            );
        }
    }

    /// The current task delegation token (minted on demand).
    async fn token(&self) -> Result<String> {
        Ok(self.delegation.token().await?)
    }
}

/// A current-thread runtime for the SDK calls of one test.
fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building the tokio runtime")
}

/// POST `{broker}/kubeclaw-gateway/v1/messages` with a delegation as `x-api-key`: (status, `Retry-After` present, body text).
fn messages_call(w: &World, token: &str, text: &str) -> Result<(u16, bool, String)> {
    let resp = reqwest::blocking::Client::new()
        .post(format!("{}/v1/messages", w.gateway_url()))
        .header("x-api-key", token)
        .json(&json!({"model": MODEL, "max_tokens": 16, "messages": [{"role": "user", "content": text}]}))
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST /v1/messages through the broker's kubeclaw-gateway route")?;
    let status = resp.status().as_u16();
    let retry_after = resp.headers().contains_key("retry-after");
    let body = resp.text().context("reading the /v1/messages body")?;
    Ok((status, retry_after, body))
}

// ---------- the coordinator's per-user cap variable ----------

/// The value of the cap variable on the live coordinator Deployment ("" when absent).
fn live_cap() -> Result<String> {
    kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "deployment/coordinator",
        "-o",
        &format!(
            "jsonpath={{.spec.template.spec.containers[0].env[?(@.name==\"{CAP_VAR}\")].value}}"
        ),
    ])
    .map(|s| s.trim().to_string())
}

/// Sets (`Some`) or removes (`None`) the cap variable on the coordinator and rolls it out, only when it differs. Refused unless the context
/// is a dedicated e2e cluster. Called BEFORE any port-forward to the coordinator is opened.
fn set_cap(value: Option<&str>) -> Result<()> {
    assert_e2e_cluster()?;
    let live = live_cap()?;
    let arg = match value {
        Some(v) if live != v => format!("{CAP_VAR}={v}"),
        None if !live.is_empty() => format!("{CAP_VAR}-"),
        _ => return Ok(()),
    };
    kubectl(&[
        "-n",
        NAMESPACE,
        "set",
        "env",
        "deployment/coordinator",
        &arg,
    ])
    .context("kubectl set env on the coordinator")?;
    restart_deployment_and_wait_stable("coordinator", "app=coordinator")
}

/// Holds the coordinator's cap at one value for a test and puts the previous setting back on drop. A value the coordinator already runs
/// changes nothing (no rollout, nothing to restore).
struct CapGuard {
    previous: String,
    changed: bool,
}

impl CapGuard {
    fn set(value: &str) -> Result<CapGuard> {
        assert_e2e_cluster()?;
        let previous = live_cap()?;
        if previous == value {
            return Ok(CapGuard {
                previous,
                changed: false,
            });
        }
        // Built before the change so a failed rollout still restores the setting.
        let guard = CapGuard {
            previous,
            changed: true,
        };
        set_cap(Some(value))?;
        Ok(guard)
    }
}

impl Drop for CapGuard {
    fn drop(&mut self) {
        if !self.changed {
            return;
        }
        let prior = (!self.previous.is_empty()).then_some(self.previous.as_str());
        if let Err(e) = set_cap(prior) {
            // A second panic during unwinding aborts, so while a test is already failing the message goes to stderr instead.
            let msg = format!("task_budgets: RESTORE FAILED, the coordinator still runs with {CAP_VAR} changed (was {:?}): {e:#}", self.previous);
            if std::thread::panicking() {
                eprintln!("{msg}");
            } else {
                panic!("{msg}");
            }
        }
    }
}

// ---------- tests ----------

/// TQ16, TQ17, TQ19, TQ22: the manifest ceiling bounds the tree. Runs start one after another under the parent; the first completes, a later
/// one fails with the exact budget text, the admin view shows `spent >= budget`, and the parent is still running and completes normally.
#[test]
fn a_capability_task_with_a_token_ceiling_stops_its_children() -> Result<()> {
    let w = World::new(&[ALICE], &echo_uses(Some(json!({"tokens": 3500})), false))?;
    let p = w.start_parent(0, None)?;
    let view = w.task_view(&p)?;
    ensure!(
        view["budget"] == json!({"tokens": 3500, "cost_microusd": null}),
        "the admin view of the new task: {view}"
    );
    ensure!(
        view["spent"] == json!({"tokens": 0, "cost_microusd": 0}),
        "nothing is spent yet: {view}"
    );

    let engine = w.engine(&p);
    let rt = runtime()?;
    let runs = rt.block_on(async {
        let mut done: Vec<RunView> = Vec::new();
        for step in 0..12 {
            let started = engine
                .start(&format!("{PAD} step {step}"), &format!("{}:{step}", p.ext))
                .await?;
            let view = engine.wait_terminal(&started.id).await?;
            let failed = view.status != "completed";
            done.push(view);
            if failed {
                break;
            }
        }
        anyhow::Ok(done)
    })?;
    let last = runs.last().context("no run was started")?;
    ensure!(
        runs.len() >= 2 && runs[0].status == "completed",
        "the first run finishes before the ceiling is reached: {:?}",
        runs.iter().map(|r| r.status.as_str()).collect::<Vec<_>>()
    );
    ensure!(
        last.status == "failed",
        "a later run must fail once the ceiling is crossed (12 runs of about 1000 tokens against 3500): {:?}",
        runs.iter().map(|r| r.status.as_str()).collect::<Vec<_>>()
    );
    ensure!(
        last.result
            .as_deref()
            .is_some_and(|t| t.contains(TOKENS_TEXT)),
        "the failed run's reason (the run view's result): {:?}",
        last.result
    );

    let view = w.wait_spent(&p, 3500)?;
    ensure!(
        view["spent"]["tokens"].as_i64() >= view["budget"]["tokens"].as_i64(),
        "spent >= budget in the admin view: {view}"
    );
    // Nothing was cancelled: the parent runs on and completes normally (the capability decides to finish with what it has).
    ensure!(
        sql(&format!("SELECT status FROM task WHERE id = '{}'", p.id))? == "running",
        "the parent task is still running after the ceiling"
    );
    w.complete(&p)?;
    wait_for(
        "the parent to complete",
        || {
            format!(
                "{:?}",
                sql(&format!("SELECT status FROM task WHERE id = '{}'", p.id))
            )
        },
        || {
            Ok(
                (sql(&format!("SELECT status FROM task WHERE id = '{}'", p.id))? == "completed")
                    .then_some(()),
            )
        },
    )?;
    Ok(())
}

/// TQ4, TQ5: the metadata `budget` can only narrow the manifest ceiling, per member. Below the manifest member it wins; above it the manifest
/// wins; a member present only in the metadata stands alone. The admin view shows the effective numbers.
#[test]
fn a_body_budget_narrows_the_manifest_ceiling() -> Result<()> {
    let w = World::new(&[ALICE], &echo_uses(Some(json!({"tokens": 5000})), false))?;

    let narrower = w.start_parent(0, Some(&json!({"tokens": 2000})))?;
    let view = w.task_view(&narrower)?;
    ensure!(
        view["budget"] == json!({"tokens": 2000, "cost_microusd": null}),
        "a body below the manifest member wins: {view}"
    );

    let wider = w.start_parent(0, Some(&json!({"tokens": 9000, "cost_microusd": 777})))?;
    let view = w.task_view(&wider)?;
    ensure!(
        view["budget"] == json!({"tokens": 5000, "cost_microusd": 777}),
        "a body above the manifest member loses to it, and a member only the body sets stands: {view}"
    );

    let absent = w.start_parent(0, None)?;
    let view = w.task_view(&absent)?;
    ensure!(
        view["budget"] == json!({"tokens": 5000, "cost_microusd": null}),
        "no body budget: the manifest ceiling alone: {view}"
    );
    Ok(())
}

/// TQ15, TQ21: the capability's own gateway calls with its task delegation are counted on the root and refused `429 task_spend_exceeded`
/// (no `Retry-After`: a task budget never resets) once the ceiling is crossed, before any model call.
#[test]
fn the_capability_own_gateway_calls_are_bounded_and_counted() -> Result<()> {
    let w = World::new(&[ALICE], &echo_uses(Some(json!({"tokens": 500})), true))?;
    let p = w.start_parent(0, None)?;
    let engine = w.engine(&p);
    let rt = runtime()?;
    let token = rt.block_on(engine.token())?;

    // Below the ceiling the call is served and counted (about 1000 tokens).
    let (status, _, body) = messages_call(&w, &token, &format!("{PAD} first"))?;
    ensure!(
        status == 200,
        "the first call, below the ceiling: {status} {body}"
    );
    let view = w.wait_spent(&p, 500)?;
    ensure!(
        view["spent"]["tokens"].as_i64() >= Some(1000),
        "the call is counted on the task: {view}"
    );

    // At or above it the next call is refused with its own code.
    let (status, retry_after, body) = messages_call(&w, &token, &format!("{PAD} second"))?;
    ensure!(status == 429, "the call past the ceiling: {status} {body}");
    ensure!(
        body.contains("task_spend_exceeded") && body.contains(TOKENS_TEXT),
        "the refusal's code and text: {body}"
    );
    ensure!(
        !body.contains("task_budget_exceeded"),
        "the nested-call budget keeps its own code: {body}"
    );
    ensure!(
        !retry_after,
        "a task budget never resets, so there is no Retry-After"
    );
    // The refused call was not counted.
    let after = w.task_view(&p)?;
    ensure!(
        after["spent"] == view["spent"],
        "a refused call adds nothing: {view} then {after}"
    );
    // Nothing else ended: the task still runs and completes.
    w.complete(&p)?;
    Ok(())
}

/// TQ23: the delegation response carries `budget` and `spent`, null for a task with no budget, numbers for one with, and `spent` follows
/// the counter.
#[test]
fn the_delegation_response_reports_budget_and_spent() -> Result<()> {
    let delegation_view = |w: &World, p: &Parent| -> Result<Value> {
        let (status, body) = gateway_post_via_broker(
            w.broker_pf.local_port,
            &format!("/v1/tasks/{}/delegation", p.ext),
            &w.svc_echo,
            &json!({}),
        )?;
        ensure!(status == 200, "POST delegation: {status} {body}");
        serde_json::from_str(&body).with_context(|| format!("delegation response not JSON: {body}"))
    };
    {
        let w = World::new(&[ALICE], &echo_uses(Some(json!({"tokens": 4000})), true))?;
        let p = w.start_parent(0, None)?;
        let v = delegation_view(&w, &p)?;
        ensure!(
            v["budget"] == json!({"tokens": 4000, "cost_microusd": null})
                && v["spent"] == json!({"tokens": 0, "cost_microusd": 0}),
            "a fresh budgeted task: {v}"
        );
        // One counted call moves `spent`; the next delegation reports it.
        let rt = runtime()?;
        let token = rt.block_on(w.engine(&p).token())?;
        let (status, _, body) = messages_call(&w, &token, &format!("{PAD} spend"))?;
        ensure!(status == 200, "the counted call: {status} {body}");
        w.wait_spent(&p, 1000)?;
        let v = delegation_view(&w, &p)?;
        ensure!(
            v["spent"]["tokens"].as_i64() >= Some(1000) && v["budget"]["tokens"] == 4000,
            "spent follows the counter: {v}"
        );
    }
    // A manifest without a task budget: both members are null.
    let w = World::new(&[ALICE], &echo_uses(None, false))?;
    let p = w.start_parent(0, None)?;
    let v = delegation_view(&w, &p)?;
    ensure!(
        v["budget"].is_null() && v["spent"].is_null(),
        "a task with no budget: {v}"
    );
    ensure!(
        v["delegation"].is_string() && v["expires_in_seconds"].is_u64(),
        "the existing members are unchanged: {v}"
    );
    Ok(())
}

/// TQ26, TQ27, TQ28: with the coordinator at `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL=3`, a user's fourth running task is refused with the
/// "(limit 3)" text (stored born cancelled with the `task_limit` reason, never running) and another user is unaffected.
#[test]
fn the_per_user_cap_follows_the_variable() -> Result<()> {
    // Before the world: the coordinator rolls, then the port-forwards open. Dropped after the world (declared first), restoring the variable.
    // The file's lock comes first: the rollout must not overlap another test of this file. It is released after the guard restores.
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let _cap = CapGuard::set("3")?;
    let w = World::new_locked(&[ALICE, BOB], &echo_uses(None, false), None)?;
    ensure!(
        live_cap()? == "3",
        "the coordinator runs with {CAP_VAR}=3 for this test"
    );
    for _ in 0..3 {
        w.start_parent(0, None)?;
    }
    let ext = unique(&format!("{EXT_PREFIX}over"));
    let reply = w.seats[0].adapter.say(
        NATIVE_USER,
        &unique("tbg-conv"),
        &World::slow_task_call(&ext, None),
        &unique("tbg-key"),
    )?;
    ensure!(
        reply.contains("(limit 3)"),
        "the fourth start of one user is refused with the configured limit: {reply}"
    );
    ensure!(
        sql(&format!(
            "SELECT status || '|' || COALESCE(cancel_reason, '') FROM task WHERE external_id = '{ext}'"
        ))? == "cancelled|task_limit",
        "the refused start is stored born cancelled with the task_limit reason"
    );
    // Another user has its own count.
    w.start_parent(1, None)
        .map_err(|e| anyhow!("another user must be unaffected by the first user's cap: {e:#}"))?;
    Ok(())
}
