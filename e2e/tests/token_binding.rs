// e2e/tests/token_binding.rs
//
// Job token revocation and pod binding against a real cluster (docs/specs/2026-12-25-v2-token-binding.md section 9.3; the operator's
// view is the INSTALL section "Job tokens: revocation and pod binding").
//
//   * `a_cancelled_background_jobs_token_is_refused_by_the_broker`: a background tool Job is cancelled; a copy of its token, presented from
//     a second pod, is refused `403 this token belongs to a job that has ended` within the cache time. Liveness is checked in every mode, so
//     the test does not change the broker.
//   * `a_token_replayed_from_another_pod_is_refused_in_enforce`: the broker runs `KUBECLAW_BROKER_POD_BINDING=enforce`; a second pod
//     presenting a live Job's token gets `403 this token cannot be used from this pod` (and an egress event `peer_mismatch`), and the Job's
//     own pod is served.
//   * `a_forged_forwarding_header_does_not_move_the_peer`: the same replay with `X-Forwarded-For`, `Forwarded`, `X-Real-IP` and the Envoy
//     address headers all claiming the Job pod's address is refused the same way, on the plane the cluster runs.
//   * `the_broker_sees_the_pod_address_on_the_rust_plane` / `..._on_the_envoy_plane`: under `enforce` the Job's own request is served, which
//     is only possible when the address the data plane hands the broker equals the address the coordinator recorded, and that recorded
//     address equals the pod's `status.podIP`.
//   * `an_established_rust_plane_tunnel_is_closed_when_the_job_is_cancelled`: a CONNECT tunnel opened with a Job token is closed by the
//     broker (`tunnel_revoked ... reason=job_ended`) within the re-check interval plus the cache time after the Job is cancelled.
//   * `a_scoped_task_is_bound_whatever_the_mode`: with the broker on `audit`, a token of a scoped run's Job replayed from another pod is
//     refused `peer_mismatch`, while an unscoped Job's token is admitted from the same pod (the audit control).
//   * `a_capability_delegation_dies_with_its_call`: the delegation a turn hands a capability is refused `call_ended` once that call has
//     returned although the turn is still running (the old behaviour was `turn_ended` at the end of the turn).
//
// The two address tests carry the step the spec asks for before this work reaches the main line: run them on the target CNI. A CNI that
// masquerades pod traffic, or a service mesh sidecar, makes them fail, which is the finding.
//
// Cluster configuration the tests need:
//   * `KUBECLAW_BROKER_POD_BINDING`: the cluster default (unset, `audit`) serves `a_cancelled_...`, `an_established_...`,
//     `a_scoped_task_...` and the capability test. `a_token_replayed_...` and the two address tests need `enforce`: each sets it with
//     `kubectl set env deployment/broker -c broker KUBECLAW_BROKER_POD_BINDING=enforce`, waits for the rollout, and puts the variable back
//     (removed when it was unset) when it ends, pass or fail. `a_scoped_task_...` and the tunnel test make sure the mode is `audit` the same way.
//     No overlay is needed; a run killed between the two changes leaves the variable set; the next run warns, and restores the e2e default (unset), never `enforce`.
//   * Envoy data plane: `the_broker_sees_the_pod_address_on_the_envoy_plane` needs the profile `KUBECLAW_E2E_DATA_PLANE=envoy` (overlay
//     `e2e/manifests-envoy`, the envoy-egress component). On the Rust profile it prints `SKIPPED:` and passes, and the Rust-plane tests
//     print `SKIPPED:` on the Envoy profile (the tunnel is closed by the Rust plane only; an Envoy tunnel is not cut).
//   * Running the file on both planes: once on the default (Rust) profile and once on the Envoy profile (`KUBECLAW_E2E_DATA_PLANE=envoy`,
//     with the Envoy overlay up), each time with `--test-threads=1`. A test for the other plane prints `SKIPPED:` and passes, so grep the
//     output for it. To make a wrong profile fail instead of skip, set `KUBECLAW_E2E_REQUIRE_PLANE=rust` or `envoy` (the plane the run is
//     meant for): the tests for the other plane still skip, but a run whose profile is not the required plane fails, and so does a
//     skipped host-fixture test (`KUBECLAW_E2E_HOST_FIXTURES=0`).
//   * Host fixtures: the tunnel test opens its tunnel through the `public-probe` entry to the acme fixture (`api.acme.test:8443`), so this
//     file runs on the fixture shard (e2e/gate/shard1-only.txt); with `KUBECLAW_E2E_HOST_FIXTURES=0` that test prints `SKIPPED:`.
//   * The capability test needs the `capability-summarise` and `capability-echo` deployments; the scoped test needs capability-echo built
//     with `start_scoped_run` and `KUBECLAW_ECHO_TEST_TOOLS=1` (as task_target_scope.rs) and the catalog entry `echo-credentialed`.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) with the images rebuilt from this branch (migration 0127, the
// coordinator, the broker). Run with `--test-threads=1`. Not run on a host without a cluster: this file is compiled only there.
mod support;

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const CHANNEL: &str = "tb-http";
const USER: &str = "tb-user";
const ADMIN: &str = "tb-admin";
const ADMIN_PW: &str = "tb-admin-password-1";
const NATIVE_USER: &str = "e2e-user";
const IMAGE: &str = "tool-slow:e2e";
/// A background tool, a foreground tool and a background tool with a public (CONNECT) entry, all over the sleeping reference tool.
const TOOL_BG: &str = "tbbg";
const TOOL_FG: &str = "tbfg";
const TOOL_TUNNEL: &str = "tbtun";
/// The tool of the scoped world and its entry (the entry task_target_scope.rs scopes to the echo upstream).
const TOOL_SCOPED: &str = "tbsc";
const CREDENTIALED: &str = "echo-credentialed";
const PUBLIC_ENTRY: &str = "public-probe";
const TUNNEL_HOST: &str = "api.acme.test:8443";
const BROKER_URL: &str = "http://broker.kubeclaw-e2e.svc.cluster.local:8443";
const BINDING_VAR: &str = "KUBECLAW_BROKER_POD_BINDING";
/// The refusal bodies of the INSTALL table.
const ENDED_TEXT: &str = "this token belongs to a job that has ended";
const MISMATCH_TEXT: &str = "this token cannot be used from this pod";
/// The scoped world's channel, user, admin and external-id prefix.
const SC_CHANNEL: &str = "tb-scope-http";
const SC_USER: &str = "tb-scope-user";
const SC_EXT_PREFIX: &str = "tb-";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const SUMMARISE_ENDPOINT: &str =
    "http://capability-summarise.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const TOKEN_SECRET: &str = "echo-service-token";
const UPSTREAM_HOST: &str = "echo-upstream.kubeclaw-e2e.svc.cluster.local";
/// The capability test's channel and user, and the gateway's default model.
const CAP_CHANNEL: &str = "tb-cap-http";
const CAP_USER: &str = "tb-cap-user";
const MODEL: &str = "claude-3-5-sonnet-fake";
const BUDGET: Duration = Duration::from_secs(120);

struct TempFile(std::path::PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// ---------- the broker's binding mode ----------

/// The live value of `KUBECLAW_BROKER_POD_BINDING` on the broker container; `None` when unset or empty (both mean `audit`).
fn live_binding_mode() -> Result<Option<String>> {
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "deployment/broker",
        "-o",
        &format!("jsonpath={{.spec.template.spec.containers[?(@.name==\"broker\")].env[?(@.name==\"{BINDING_VAR}\")].value}}"),
    ])?;
    let v = out.trim();
    Ok((!v.is_empty()).then(|| v.to_string()))
}

/// Sets (or, for `None`, removes) the variable on the broker container and waits for the rollout to settle.
fn set_binding_mode(mode: Option<&str>) -> Result<()> {
    let arg = match mode {
        Some(m) => format!("{BINDING_VAR}={m}"),
        None => format!("{BINDING_VAR}-"),
    };
    kubectl(&[
        "-n",
        NAMESPACE,
        "set",
        "env",
        "deployment/broker",
        "-c",
        "broker",
        &arg,
    ])
    .context("kubectl set env on the broker")?;
    wait_for_rollout_stable(
        "broker",
        "app=broker",
        Duration::from_secs(180),
        Duration::from_secs(90),
    )
}

/// Holds the broker in one binding mode for a test and puts the previous setting back on drop. A mode the broker already runs changes
/// nothing (no rollout, nothing to restore).
struct BindingGuard {
    previous: Option<String>,
    changed: bool,
}

impl BindingGuard {
    fn set(mode: &str) -> Result<BindingGuard> {
        // The e2e default is unset (audit). A value of `enforce` found here is the leftover of a killed run, never a setting to keep:
        // restore to the default, not to it.
        let found = live_binding_mode()?;
        if let Some(f) = found.as_deref() {
            if f != "audit" {
                eprintln!("token_binding: WARNING the broker starts this test with {BINDING_VAR}={f} (the e2e default is unset); a leftover of a killed run?");
            }
        }
        let previous = found.clone().filter(|v| v != "enforce");
        let effective = found.as_deref().unwrap_or("audit");
        if effective == mode {
            return Ok(BindingGuard {
                previous,
                changed: false,
            });
        }
        // Built before the change so a failed rollout still restores the setting.
        let guard = BindingGuard {
            previous,
            changed: true,
        };
        set_binding_mode(Some(mode))?;
        Ok(guard)
    }
}

impl Drop for BindingGuard {
    fn drop(&mut self) {
        if !self.changed {
            return;
        }
        if let Err(e) = set_binding_mode(self.previous.as_deref()) {
            // Later tests would run against a broker in another mode: fail loudly. A second panic during unwinding aborts, so while a
            // test is already failing the message goes to stderr instead.
            let msg = format!("token_binding: RESTORE FAILED, the broker still runs with {BINDING_VAR} changed: {e:#}");
            if std::thread::panicking() {
                eprintln!("{msg}");
            } else {
                panic!("{msg}");
            }
        }
    }
}

// ---------- the world of the background and foreground tools ----------

/// Cancels this suite's running job rows (the reaper then deletes their Jobs), waits for the Jobs to go, and removes the rows. Deletes ALL
/// `source = 'job'` task rows of the cluster, as background_jobs.rs does: acceptable only on the dedicated e2e cluster.
struct Cleanup;

impl Cleanup {
    fn sweep() {
        if let Err(e) = assert_e2e_cluster() {
            panic!("token_binding cleanup refused: {e:#}");
        }
        let _ = psql_scalar("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:e2e-cleanup', cancel_reason = 'e2e' WHERE source = 'job' AND status = 'running'");
        let reaped = wait_until(
            "background Jobs to be reaped",
            Duration::from_secs(60),
            Duration::from_secs(1),
            || Ok(bg_jobs()?.is_empty().then_some(())),
            || format!("{:?}", bg_jobs()),
        );
        if let Err(e) = reaped {
            eprintln!(
                "token_binding cleanup: the reaper left Jobs behind, deleting them by label: {e:#}"
            );
        }
        if let Err(e) = kubectl(&[
            "-n",
            NAMESPACE,
            "delete",
            "jobs",
            "-l",
            "kubeclaw.io/source=background",
            "--wait=false",
        ]) {
            eprintln!("token_binding cleanup: deleting Jobs by label failed: {e:#}");
        }
        for sql in [
            "DELETE FROM task WHERE source = 'job'".to_string(),
            format!("DELETE FROM task WHERE source = 'agent' AND parent_task_id IN (SELECT id FROM task WHERE external_id LIKE '{SC_EXT_PREFIX}%')"),
            format!("DELETE FROM task WHERE external_id LIKE '{SC_EXT_PREFIX}%'"),
            format!("DELETE FROM conversation WHERE channel_instance_id IN ('{CHANNEL}', '{SC_CHANNEL}', '{CAP_CHANNEL}')"),
            format!("UPDATE egress_workload SET ended_at = now() WHERE ended_at IS NULL AND tool IN ('{TOOL_BG}', '{TOOL_FG}', '{TOOL_TUNNEL}', '{TOOL_SCOPED}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("token_binding cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

/// Names of the background Jobs (`kubeclaw-bg-*`) in the namespace.
fn bg_jobs() -> Result<Vec<String>> {
    Ok(job_names()?
        .into_iter()
        .filter(|n| n.starts_with("kubeclaw-bg-"))
        .collect())
}

/// The seeded cluster state of one test. Field order is drop order: the adapter stops before its port-forward, the cleanup runs last.
struct World {
    adapter: ChannelHttpProcess,
    admin: AdminSession,
    _credential: TempFile,
    _coord_pf: PortForward,
    _cleanup: Cleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl World {
    fn new() -> Result<World> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        ensure_control_plane()?;
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        background_jobs_configured(&admin)?;
        Cleanup::sweep();
        let cleanup = Cleanup;
        let credential = seed_e2e_fixture_with_capability_and(
            CHANNEL,
            USER,
            &[
                &format!("tool:{TOOL_BG}"),
                &format!("tool:{TOOL_FG}"),
                &format!("tool:{TOOL_TUNNEL}"),
                // A background call is refused before its Job starts unless the user may use the tool's declared credential.
                &format!("credential:{CREDENTIALED}"),
                &format!("credential:{PUBLIC_ENTRY}"),
            ],
            &[],
            &[
                "--register-tool",
                &format!("{TOOL_BG}:{IMAGE}:{CREDENTIALED}"),
                "--tool-background",
                &format!("{TOOL_BG}:300"),
                "--register-tool",
                &format!("{TOOL_FG}:{IMAGE}:{CREDENTIALED}"),
                "--register-tool",
                &format!("{TOOL_TUNNEL}:{IMAGE}:{PUBLIC_ENTRY}"),
                "--tool-background",
                &format!("{TOOL_TUNNEL}:300"),
            ],
        )?;
        let credential_file = write_temp_credential("tb", &credential);
        let credential_guard = TempFile(credential_file.clone());
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(
            &channel_http_binary()?,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            CHANNEL,
            &credential_file,
        )?;
        Ok(World {
            adapter,
            admin,
            _credential: credential_guard,
            _coord_pf: coord_pf,
            _cleanup: cleanup,
            _serial: serial,
        })
    }

    /// One model turn calling the background tool `tool` with `args`; the id of the task (and of the Job's registry row) it started.
    fn start_bg(&self, tool: &str, args: Value) -> Result<String> {
        let reply = self.adapter.say(
            NATIVE_USER,
            &unique("tb-conv"),
            &format!("CALL_TOOL:{tool}:{args}"),
            &unique("tb-key"),
        )?;
        task_handle(&reply, tool)
    }

    /// Waits for the registry to hold the pod address of the background Job `id` and returns it.
    fn wait_registered(&self, id: &str) -> Result<String> {
        wait_until(
            &format!("the pod address of Job {id} in the registry"),
            BUDGET,
            Duration::from_millis(500),
            || {
                let ip = psql_scalar(&format!(
                    "SELECT coalesce(host(pod_ip), '') FROM egress_workload WHERE job_id = '{id}'"
                ))?;
                Ok((!ip.trim().is_empty()).then(|| ip.trim().to_string()))
            },
            || {
                format!(
                    "row: {:?}; pods: {:?}",
                    psql_scalar(&format!("SELECT ended_at IS NOT NULL, coalesce(host(pod_ip), '-') FROM egress_workload WHERE job_id = '{id}'")),
                    kubectl(&["-n", NAMESPACE, "get", "pods", "-l", &format!("job-name=kubeclaw-bg-{id}"), "-o", "wide"])
                )
            },
        )
    }

    /// A tool call of the foreground tool `tbfg` that makes one broker request from its own pod and reports the answer's status.
    fn own_pod_status(&self) -> Result<u64> {
        let args = json!({"seconds": 0, "introspect": true});
        let text = self.adapter.say(
            NATIVE_USER,
            &unique("tb-conv"),
            &format!("CALL_TOOL:{TOOL_FG}:{args}"),
            &unique("tb-key"),
        )?;
        let out = first_json_object(&text)
            .map_err(|e| anyhow::anyhow!("the tool result is not JSON ({e}): {text}"))?;
        out["introspect"]["broker"]["status"]
            .as_u64()
            .with_context(|| format!("no introspect.broker.status in the tool output: {text}"))
    }
}

/// The id from `task <id> started: background tool <tool>`.
fn task_handle(reply: &str, tool: &str) -> Result<String> {
    let rest = reply
        .split("task ")
        .nth(1)
        .with_context(|| format!("no task handle in: {reply}"))?;
    let id = rest
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string();
    ensure!(
        reply.contains(&format!("task {id} started: background tool {tool}")),
        "unexpected handle text: {reply}"
    );
    Ok(id)
}

/// The token of the background Job `id`, read from its Secret (test-only).
fn bg_token(id: &str) -> Result<String> {
    secret_token(&format!("kubeclaw-bg-token-{id}"))
}

fn secret_token(secret: &str) -> Result<String> {
    let t = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "secret",
        secret,
        "-o",
        "go-template={{index .data \"token\" | base64decode}}",
    ])?;
    ensure!(!t.trim().is_empty(), "the Secret {secret} holds no token");
    Ok(t.trim().to_string())
}

/// `status.podIP` of the pod of Job `job`.
fn job_pod_ip(job: &str) -> Result<String> {
    let ip = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "pods",
        "-l",
        &format!("job-name={job}"),
        "-o",
        "jsonpath={.items[0].status.podIP}",
    ])?;
    ensure!(
        !ip.trim().is_empty(),
        "the pod of Job {job} has no address yet"
    );
    Ok(ip.trim().to_string())
}

fn pod_ip(pod: &str) -> Result<String> {
    Ok(kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "pod",
        pod,
        "-o",
        "jsonpath={.status.podIP}",
    ])?
    .trim()
    .to_string())
}

// ---------- replaying a token from a second pod ----------

fn probe_spec() -> ProbeSpec {
    ProbeSpec::curl(&[("kubeclaw.io/workload", "true")], true)
}

/// What the broker answered a replayed token, and where the replay came from.
#[derive(Debug, PartialEq, Eq)]
struct Replay {
    status: u16,
    body: String,
    /// The probe pod's name and the local address of its connection (what the broker sees as the peer).
    pod: String,
    local_ip: String,
}

/// One GET of `<broker>/<entry>/get` from a standing probe pod with `token` in the capability header.
fn replay(token: &str, entry: &str) -> Result<Replay> {
    replay_claiming(token, entry, None)
}

/// The request headers a client can use to claim another source address.
const FORWARDING_HEADERS: [&str; 4] = [
    "X-Forwarded-For",
    "X-Real-IP",
    "X-Envoy-External-Address",
    "X-Envoy-Original-Dst-Host",
];

/// [`replay`], with every forwarding header (and `Forwarded`) claiming `claimed` as the client address when it is `Some`.
fn replay_claiming(token: &str, entry: &str, claimed: Option<&str>) -> Result<Replay> {
    let forged = claimed.map_or_else(String::new, |ip| {
        let mut h: String = FORWARDING_HEADERS
            .iter()
            .map(|name| format!("-H '{name}: {ip}' "))
            .collect();
        h.push_str(&format!("-H 'Forwarded: for={ip}' "));
        h
    });
    let script = format!(
        "echo POD=$(hostname); \
         curl -s --max-time 15 -o /tmp/b -w 'LOCAL=%{{local_ip}}\\nSTATUS=%{{http_code}}\\n' {forged}-H \"x-kubeclaw-token: $T\" '{BROKER_URL}/{entry}/get'; \
         echo 'BODY='; head -c 2000 /tmp/b; true"
    );
    let out = probe_exec(&probe_spec(), &script, &[("T", token)])?;
    parse_replay(&out)
}

fn parse_replay(out: &str) -> Result<Replay> {
    let (mut pod, mut local_ip, mut status, mut body, mut in_body) =
        (String::new(), String::new(), None, String::new(), false);
    for line in out.lines() {
        if in_body {
            body.push_str(line);
            body.push('\n');
        } else if line == "BODY=" {
            in_body = true;
        } else if let Some(v) = line.strip_prefix("POD=") {
            pod = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("LOCAL=") {
            local_ip = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("STATUS=") {
            status = v.trim().parse::<u16>().ok();
        }
    }
    Ok(Replay {
        status: status
            .with_context(|| format!("HARNESS_BROKEN: the replay printed no STATUS=: {out}"))?,
        body: body.trim().to_string(),
        pod,
        local_ip,
    })
}

#[test]
fn replay_output_parses() {
    let r = parse_replay("POD=probe-1\nLOCAL=10.244.0.9\nSTATUS=403\nBODY=\nthis token cannot be used from this pod\n").unwrap();
    assert_eq!(
        r,
        Replay {
            status: 403,
            body: MISMATCH_TEXT.into(),
            pod: "probe-1".into(),
            local_ip: "10.244.0.9".into()
        }
    );
    assert!(parse_replay("POD=x\nBODY=\n").is_err());
}

#[test]
fn only_the_e2e_contexts_pass_the_cluster_guard() {
    assert!(
        ensure_e2e_context("kubeclaw-e2e").is_ok() && ensure_e2e_context("kubeclaw-e2e-2").is_ok()
    );
    // The default context name of a bare cluster, spelled so the context-pin scan does not read it as a cluster invocation.
    let bare = format!("{}{}", "mini", "kube");
    assert!(ensure_e2e_context("kubeclaw-local").is_err() && ensure_e2e_context(&bare).is_err());
}

#[test]
fn task_handles_parse() {
    assert_eq!(
        task_handle("task 7c9e started: background tool tbbg", "tbbg").unwrap(),
        "7c9e"
    );
    assert!(task_handle("task 7c9e started: background tool other", "tbbg").is_err());
    assert!(task_handle("nothing here", "tbbg").is_err());
}

// ---------- 1. a cancelled background Job ----------

#[test]
fn a_cancelled_background_jobs_token_is_refused_by_the_broker() -> Result<()> {
    let w = World::new()?;
    let id = w.start_bg(TOOL_BG, json!({"seconds": 300}))?;
    w.wait_registered(&id)?;
    let token = bg_token(&id)?;

    // Control: while the Job lives the token is not refused as ended. Which of 200 (audit, off) or the binding refusal (enforce) answers
    // depends on the broker's mode, which this test does not change: liveness is checked in every mode.
    let before = replay(&token, CREDENTIALED)?;
    ensure!(
        !before.body.contains(ENDED_TEXT)
            && (before.status == 200
                || (before.status == 403 && before.body.contains(MISMATCH_TEXT))),
        "a live Job's token was answered {} {}",
        before.status,
        before.body
    );

    w.admin.json(&["task", "cancel", &id])?;
    let cancelled = Instant::now();
    // The live cache entry lasts 8 to 10 s; allow the cancel's own latency on top.
    let refused = wait_until(
        "the broker to refuse the cancelled Job's token",
        Duration::from_secs(25),
        Duration::from_secs(1),
        || {
            let r = replay(&token, CREDENTIALED)?;
            Ok(r.body.contains(ENDED_TEXT).then_some(r))
        },
        || "still served".to_string(),
    )?;
    ensure!(
        refused.status == 403,
        "job_ended is a 403, got {} {}",
        refused.status,
        refused.body
    );
    ensure!(
        cancelled.elapsed() <= Duration::from_secs(20),
        "the refusal took {:?}",
        cancelled.elapsed()
    );
    ensure!(
        psql_scalar(&format!(
            "SELECT ended_at IS NOT NULL FROM egress_workload WHERE job_id = '{id}'"
        ))? == "t",
        "the registry row of the cancelled Job is not ended"
    );
    Ok(())
}

// ---------- 2. another pod, enforce ----------

/// The egress events of `reason` of the Job `job_id` (rows of earlier runs for the same tool never count). The newest rows come first and
/// the page is the largest the route gives, so a new row cannot be hidden behind old ones.
fn events_of(admin: &AdminSession, reason: &str, tool: &str, job_id: &str) -> Result<Vec<Value>> {
    let body: Value = reqwest::blocking::Client::new()
        .get(format!(
            "{}/admin/egress-events?reason={reason}&tool={tool}&limit=100",
            admin.addr
        ))
        .bearer_auth(&admin.token)
        .timeout(Duration::from_secs(20))
        .send()
        .context("GET /admin/egress-events")?
        .error_for_status()?
        .json()?;
    Ok(body["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r["job_id"] == job_id || r["workload"] == job_id)
        .collect())
}

#[test]
fn a_token_replayed_from_another_pod_is_refused_in_enforce() -> Result<()> {
    let w = World::new()?;
    let _mode = BindingGuard::set("enforce")?;
    let id = w.start_bg(TOOL_BG, json!({"seconds": 300}))?;
    w.wait_registered(&id)?;
    let token = bg_token(&id)?;

    let r = replay(&token, CREDENTIALED)?;
    ensure!(
        r.status == 403 && r.body == MISMATCH_TEXT,
        "a live Job's token from another pod was answered {} {:?}, want 403 {MISMATCH_TEXT:?}",
        r.status,
        r.body
    );
    // The refusal is reported as an egress event of the Job's tool.
    wait_until(
        "the peer_mismatch egress event",
        Duration::from_secs(40),
        Duration::from_millis(500),
        || Ok((!events_of(&w.admin, "peer_mismatch", TOOL_BG, &id)?.is_empty()).then_some(())),
        || format!("{:?}", events_of(&w.admin, "peer_mismatch", TOOL_BG, &id)),
    )?;
    // Control: the Job's own pod is served under the same mode.
    ensure!(
        w.own_pod_status()? == 200,
        "a Job's own request was not served under enforce"
    );
    Ok(())
}

/// A client cannot name its own source address: with every forwarding header claiming the Job pod's address, a second pod's replay is
/// still refused, on whichever data plane the cluster runs.
#[test]
fn a_forged_forwarding_header_does_not_move_the_peer() -> Result<()> {
    let w = World::new()?;
    let _mode = BindingGuard::set("enforce")?;
    let id = w.start_bg(TOOL_BG, json!({"seconds": 300}))?;
    let registered = w.wait_registered(&id)?;
    let token = bg_token(&id)?;

    let r = replay_claiming(&token, CREDENTIALED, Some(&registered))?;
    ensure!(
        r.local_ip != registered,
        "HARNESS_BROKEN: the probe pod has the Job pod's address {registered}"
    );
    ensure!(
        r.status == 403 && r.body == MISMATCH_TEXT,
        "a replay claiming the Job pod's address {registered} in its forwarding headers was answered {} {:?}, want 403 {MISMATCH_TEXT:?}",
        r.status,
        r.body
    );
    // Control: the Job's own pod is served under the same mode.
    ensure!(
        w.own_pod_status()? == 200,
        "a Job's own request was not served under enforce"
    );
    Ok(())
}

// ---------- 3 and 4. the address the broker sees ----------

/// The plane the operator requires this run to be (`KUBECLAW_E2E_REQUIRE_PLANE=rust|envoy`; unset = no requirement). A run whose profile
/// is another plane fails instead of skipping its tests, and so does a required run that would skip for lack of host fixtures.
fn required_plane() -> Result<Option<String>> {
    match std::env::var("KUBECLAW_E2E_REQUIRE_PLANE") {
        Err(_) => Ok(None),
        Ok(v) if v.is_empty() => Ok(None),
        Ok(v) if v == "rust" || v == "envoy" => Ok(Some(v)),
        Ok(v) => bail!("KUBECLAW_E2E_REQUIRE_PLANE is {v:?}; it must be `rust` or `envoy`"),
    }
}

/// Fails when a required plane is set and this run's profile is not it.
fn check_required_plane() -> Result<()> {
    if let Some(want) = required_plane()? {
        let have = if data_plane_is_envoy() {
            "envoy"
        } else {
            "rust"
        };
        ensure!(
            want == have,
            "KUBECLAW_E2E_REQUIRE_PLANE is {want} but this profile runs the {have} data plane (KUBECLAW_E2E_DATA_PLANE)"
        );
    }
    Ok(())
}

/// Under `enforce` the broker serves a Job's request only when the data plane's peer address equals the recorded address. So: the recorded
/// address is the pod's `status.podIP`, the Job's own request is served, and a request from a pod that is not the Job's is not.
fn peer_is_the_pod_address(this_plane_is_envoy: bool) -> Result<()> {
    check_required_plane()?;
    if data_plane_is_envoy() != this_plane_is_envoy {
        println!(
            "SKIPPED: this test is for the {} data plane (KUBECLAW_E2E_DATA_PLANE is {:?})",
            if this_plane_is_envoy { "envoy" } else { "rust" },
            std::env::var("KUBECLAW_E2E_DATA_PLANE").ok()
        );
        return Ok(());
    }
    let w = World::new()?;
    let _mode = BindingGuard::set("enforce")?;
    let id = w.start_bg(TOOL_BG, json!({"seconds": 300}))?;
    let registered = w.wait_registered(&id)?;
    let actual = job_pod_ip(&format!("kubeclaw-bg-{id}"))?;
    ensure!(
        registered == actual,
        "the registry holds {registered}, the pod's status.podIP is {actual}"
    );

    ensure!(w.own_pod_status()? == 200, "the Job's own request was refused: the broker does not see its pod address as the registered one");

    // The second pod's address is what the broker would have to see for a match: its connection's local address is its own status.podIP.
    let other = replay(&bg_token(&id)?, CREDENTIALED)?;
    ensure!(
        other.local_ip == pod_ip(&other.pod)?,
        "the probe pod connects from {} but its status.podIP is {}",
        other.local_ip,
        pod_ip(&other.pod)?
    );
    ensure!(
        other.status == 403 && other.body == MISMATCH_TEXT,
        "another pod's request was answered {} {:?}",
        other.status,
        other.body
    );
    Ok(())
}

/// Run on the target CNI before merging to the main line: a CNI that masquerades pod traffic fails this test, which is the finding.
#[test]
fn the_broker_sees_the_pod_address_on_the_rust_plane() -> Result<()> {
    peer_is_the_pod_address(false)
}

/// Run on the target CNI before merging to the main line. Needs `KUBECLAW_E2E_DATA_PLANE=envoy`; prints `SKIPPED:` otherwise.
#[test]
fn the_broker_sees_the_pod_address_on_the_envoy_plane() -> Result<()> {
    peer_is_the_pod_address(true)
}

// ---------- 5. an established tunnel ----------

#[test]
fn an_established_rust_plane_tunnel_is_closed_when_the_job_is_cancelled() -> Result<()> {
    check_required_plane()?;
    if data_plane_is_envoy() {
        println!("SKIPPED: an established tunnel is closed by the Rust plane only; the Envoy plane does not cut it");
        return Ok(());
    }
    if std::env::var("KUBECLAW_E2E_HOST_FIXTURES").ok().as_deref() == Some("0") {
        ensure!(
            required_plane()?.is_none(),
            "KUBECLAW_E2E_REQUIRE_PLANE is set but this profile has no host fixtures, so the tunnel test would skip"
        );
        println!(
            "SKIPPED: this profile has no host fixtures (the tunnel reaches the acme fixture)"
        );
        return Ok(());
    }
    let w = World::new()?;
    // The tunnel is opened from a second pod, so the broker must admit a token from another pod.
    let _mode = BindingGuard::set("audit")?;
    let id = w.start_bg(TOOL_TUNNEL, json!({"seconds": 300}))?;
    w.wait_registered(&id)?;
    let token = bg_token(&id)?;

    let opened = |l: &str| {
        l.contains("tunnel_audit event=connect")
            && l.contains(&format!("workload={id} "))
            && l.contains("decision=allowed")
    };
    let revoked = |l: &str| l.contains(&format!("tunnel_revoked job={id} reason=job_ended"));
    let (opened_before, revoked_before) = (
        count_matching_log_lines("broker", opened)?,
        count_matching_log_lines("broker", revoked)?,
    );

    // One curl, 50 requests of about a second each over one keep-alive connection: one CONNECT, then the tunnel stays open.
    let script = format!(
        "URLS=''; i=0; while [ $i -lt 50 ]; do URLS=\"$URLS https://{TUNNEL_HOST}/delay/1\"; i=$((i+1)); done; \
         curl -s --max-time 110 --cacert /ca/ca.pem -x \"http://k:$T@broker.{NAMESPACE}.svc.cluster.local:8443\" -w '\\nR %{{http_code}}\\n' $URLS"
    );
    let spec = ProbeSpec::curl(&[("kubeclaw.io/workload", "true")], true)
        .with_secret_mount("dynamic-ca", "/ca");
    let probe = std::thread::spawn(move || {
        probe_exec_bounded(&spec, &script, &[("T", token.as_str())], 130)
    });

    wait_for_a_new_matching_log_line("broker", opened_before, opened, Duration::from_secs(90))
        .context("the tunnel never opened with the Job's token")?;
    std::thread::sleep(Duration::from_secs(3));
    w.admin.json(&["task", "cancel", &id])?;
    let cancelled = Instant::now();
    // The cache entry (8 to 10 s) plus one re-check tick (10 s) plus the cancel's own latency.
    wait_for_a_new_matching_log_line("broker", revoked_before, revoked, Duration::from_secs(45))
        .context("the broker never closed the tunnel of the cancelled Job")?;
    ensure!(
        cancelled.elapsed() <= Duration::from_secs(40),
        "the tunnel was closed after {:?}",
        cancelled.elapsed()
    );

    let out = probe
        .join()
        .map_err(|_| anyhow::anyhow!("the probe thread panicked"))??;
    let codes: Vec<&str> = out
        .lines()
        .filter_map(|l| l.strip_prefix("R "))
        .map(str::trim)
        .collect();
    ensure!(
        codes.contains(&"200"),
        "no request was answered through the tunnel before the end: {out}"
    );
    ensure!(
        codes.iter().any(|c| *c != "200"),
        "every request was answered, the tunnel was not closed in the client's view: {out}"
    );
    Ok(())
}

// ---------- 6. a scoped task ----------

/// The scoped world: the echo capability's `start_scoped_run` starts a background run whose tool call is a scoped Job.
struct ScopedWorld {
    adapter: ChannelHttpProcess,
    _admin: AdminSession,
    _credential: TempFile,
    _coord_pf: PortForward,
    _cleanup: ScopedCleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
}

struct ScopedCleanup;

impl ScopedCleanup {
    fn sweep() {
        if let Err(e) = kubectl(&[
            "-n",
            NAMESPACE,
            "delete",
            "secret",
            TOKEN_SECRET,
            "--ignore-not-found",
        ]) {
            eprintln!("token_binding cleanup failed (delete secret): {e:#}");
        }
        for sql in [
            format!("DELETE FROM task WHERE source = 'agent' AND parent_task_id IN (SELECT id FROM task WHERE external_id LIKE '{SC_EXT_PREFIX}%')"),
            format!("DELETE FROM task WHERE external_id LIKE '{SC_EXT_PREFIX}%'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{SC_CHANNEL}'"),
            format!("UPDATE egress_workload SET ended_at = now() WHERE ended_at IS NULL AND tool = '{TOOL_SCOPED}'"),
            format!("DELETE FROM tool_manifest WHERE name = '{TOOL_SCOPED}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("token_binding cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for ScopedCleanup {
    fn drop(&mut self) {
        ScopedCleanup::sweep();
    }
}

impl ScopedWorld {
    fn new() -> Result<ScopedWorld> {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        ensure_control_plane()?;
        ScopedCleanup::sweep();
        let cleanup = ScopedCleanup;
        let admin = admin_session(ADMIN, ADMIN_PW)?;
        background_tasks_configured(&admin)?;
        let tool = format!("{TOOL_SCOPED}:{IMAGE}:{CREDENTIALED}");
        let uses = format!(
            "echo:{}",
            json!({"tasks": true, "agents": [{"profile": "general", "tools": [TOOL_SCOPED]}]})
        );
        let credential = seed_e2e_fixture_with_capability_and(
            SC_CHANNEL,
            SC_USER,
            &[
                "capability:echo",
                "tool:kubeclaw/run_agent",
                "agent:general",
                &format!("tool:{TOOL_SCOPED}"),
            ],
            &[("echo", ECHO_ENDPOINT, &[])],
            &[
                "--capability-uses",
                &uses,
                "--register-tool",
                &tool,
                "--grant-tool",
                TOOL_SCOPED,
            ],
        )?;
        // The tool sleeps up to 25 s inside the run: allow it.
        psql_scalar(&format!(
            "UPDATE tool_manifest SET timeout_seconds = 120 WHERE name = '{TOOL_SCOPED}'"
        ))?;
        let credential_file = write_temp_credential("tbscope", &credential);
        let credential_guard = TempFile(credential_file.clone());
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(
            &channel_http_binary()?,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            SC_CHANNEL,
            &credential_file,
        )?;
        // The echo pod reads its own service token from this Secret (an optional env source, read at start): create it, restart the pod.
        let svc_echo = mint_service_token(&admin, "echo")?;
        kubectl_apply(&format!(
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: {TOKEN_SECRET}\ntype: Opaque\nstringData:\n  token: \"{svc_echo}\"\n"
        ))?;
        kubectl(&[
            "-n",
            NAMESPACE,
            "rollout",
            "restart",
            "deployment/capability-echo",
        ])?;
        ensure!(
            wait_for_deployment("capability-echo", Duration::from_secs(180))
                == RolloutOutcome::Ready,
            "HARNESS_BROKEN: deployment/capability-echo did not become Ready after the restart"
        );
        Ok(ScopedWorld {
            adapter,
            _admin: admin,
            _credential: credential_guard,
            _coord_pf: coord_pf,
            _cleanup: cleanup,
            _serial: serial,
        })
    }

    /// One model turn calling `echo__slow_task`: the capability task `ext` exists afterwards, running.
    fn start_parent(&self, ext: &str) -> Result<()> {
        let reply = self.adapter.say(
            NATIVE_USER,
            &unique("tb-conv"),
            &format!(
                "CALL_TOOL:echo__slow_task:{}",
                json!({"external_id": ext, "deadline_seconds": 3600, "description": "token binding parent"})
            ),
            &unique("tb-key"),
        )?;
        ensure!(
            reply.contains("started:"),
            "PRECONDITION: the parent task was not registered (reply: {reply}); rebuild the images and re-apply with `cd e2e && ./cluster-up.sh`"
        );
        Ok(())
    }

    /// One model turn calling `echo__start_scoped_run`; the answer is the gateway's `<status> <body>`.
    fn start_run(&self, ext: &str, script: &str, scope: &Value, key: &str) -> Result<(u16, Value)> {
        let args = json!({
            "external_id": ext,
            "profile": "general",
            "task": script,
            "idempotency_key": key,
            "target_scope": scope,
        });
        let reply = self.adapter.say(
            NATIVE_USER,
            &unique("tb-conv"),
            &format!("CALL_TOOL:echo__start_scoped_run:{args}"),
            &unique("tb-key"),
        )?;
        parse_start_answer(&reply)
    }
}

/// The `<status> <json body>` the echo tool returns, found in the reply as three digits that start a word and are followed by ` {`.
fn parse_start_answer(reply: &str) -> Result<(u16, Value)> {
    let bytes = reply.as_bytes();
    for at in 0..bytes.len().saturating_sub(5) {
        let word_start = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        if word_start
            && bytes[at..at + 3].iter().all(u8::is_ascii_digit)
            && &bytes[at + 3..at + 5] == b" {"
        {
            let status: u16 = reply[at..at + 3].parse()?;
            let mut stream =
                serde_json::Deserializer::from_str(&reply[at + 4..]).into_iter::<Value>();
            let body = stream.next().and_then(Result::ok).unwrap_or(Value::Null);
            return Ok((status, body));
        }
    }
    bail!("no `<status> {{body}}` in the start answer: {reply}")
}

#[test]
fn start_answers_parse() {
    let (status, body) = parse_start_answer("started 202 {\"id\": \"r1\"} done").unwrap();
    assert_eq!((status, body["id"].as_str()), (202, Some("r1")));
    assert!(parse_start_answer("no answer").is_err());
}

/// The live Job of `TOOL_SCOPED` selected by `filter` (a SQL condition on `egress_workload`): its id once its pod address is recorded.
fn live_scoped_tool_job(filter: &str) -> Result<String> {
    wait_until(
        "a live tool Job with a recorded pod address",
        BUDGET,
        Duration::from_millis(500),
        || {
            let id = psql_scalar(&format!(
                "SELECT job_id FROM egress_workload WHERE tool = '{TOOL_SCOPED}' AND ended_at IS NULL AND pod_ip IS NOT NULL AND {filter} \
                 ORDER BY created_at DESC LIMIT 1"
            ))?;
            Ok((!id.trim().is_empty()).then(|| id.trim().to_string()))
        },
        || {
            format!("{:?}", psql_scalar(&format!("SELECT job_id, ended_at, pod_ip, agent_run_id FROM egress_workload WHERE tool = '{TOOL_SCOPED}'")))
        },
    )
}

#[test]
fn a_scoped_task_is_bound_whatever_the_mode() -> Result<()> {
    let w = ScopedWorld::new()?;
    // The mode the scoped token must ignore: `audit` admits an unscoped token from another pod, as the control below shows.
    let _mode = BindingGuard::set("audit")?;
    let ext = unique(&format!("{SC_EXT_PREFIX}bound"));
    w.start_parent(&ext)?;
    let scope = json!({"targets": [{"host": UPSTREAM_HOST, "ports": [8080]}]});
    let script = format!(
        "CALL_TOOLS:{}",
        json!([{"name": TOOL_SCOPED, "input": {"seconds": 25}}])
    );
    let (status, view) = w.start_run(&ext, &script, &scope, &format!("{ext}:0"))?;
    ensure!(status == 202, "the scoped start: {status} {view}");
    let run_id = view["id"].as_str().context("no run id")?.to_string();

    let scoped = live_scoped_tool_job(&format!("agent_run_id = '{run_id}'"))?;
    let token = secret_token(&format!("kubeclaw-tool-token-{scoped}"))?;
    let r = replay(&token, CREDENTIALED)?;
    ensure!(
        r.status == 403 && r.body == MISMATCH_TEXT,
        "a scoped Job's token from another pod was answered {} {:?} with the broker on audit, want 403 {MISMATCH_TEXT:?}",
        r.status,
        r.body
    );

    // Control: an unscoped Job's token, from the same pod and under the same mode, is admitted.
    let conv = unique("tb-conv");
    let turn = w.adapter.say_in_background(
        NATIVE_USER,
        &conv,
        &format!("CALL_TOOL:{TOOL_SCOPED}:{}", json!({"seconds": 20})),
        &unique("tb-key"),
    );
    let unscoped = live_scoped_tool_job("agent_run_id IS NULL AND turn_id IS NOT NULL")?;
    let ctl = replay(
        &secret_token(&format!("kubeclaw-tool-token-{unscoped}"))?,
        CREDENTIALED,
    )?;
    ensure!(
        ctl.status == 200,
        "an unscoped Job's token from another pod was answered {} {:?} under audit",
        ctl.status,
        ctl.body
    );
    turn.join()
        .map_err(|_| anyhow::anyhow!("the control turn thread panicked"))??;
    Ok(())
}

// ---------- 7. a capability delegation ----------

/// `sub` claim of a JWT (payload only, signature NOT checked: a test-side peek).
fn jwt_sub(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    v["sub"].as_str().map(str::to_string)
}

#[test]
fn jwt_sub_reads_the_subject() {
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"sub":"u-1"}"#);
    assert_eq!(jwt_sub(&format!("h.{payload}.s")).as_deref(), Some("u-1"));
    assert_eq!(jwt_sub("nonsense"), None);
}

/// The delegation token the summarise capability last received (`GET /debug/last-delegation`, through a port-forward to it).
fn last_delegation(port: u16) -> Result<Option<String>> {
    let v: Value = reqwest::blocking::get(format!("http://127.0.0.1:{port}/debug/last-delegation"))
        .context("GET /debug/last-delegation")?
        .json()?;
    Ok(v["token"].as_str().map(str::to_string))
}

/// POST /v1/messages through the broker's gateway route with `token` as the delegation.
fn messages_post(broker_port: u16, token: &str) -> Result<(u16, Value)> {
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://127.0.0.1:{broker_port}/kubeclaw-gateway/v1/messages"))
        .header("x-api-key", token)
        .json(&json!({"model": MODEL, "max_tokens": 16, "messages": [{"role": "user", "content": "replay"}]}))
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST /v1/messages through the broker's kubeclaw-gateway route")?;
    let status = resp.status().as_u16();
    Ok((status, resp.json::<Value>().unwrap_or(Value::Null)))
}

struct CapCleanup;

impl Drop for CapCleanup {
    fn drop(&mut self) {
        if let Err(e) = psql_scalar(&format!(
            "DELETE FROM conversation WHERE channel_instance_id = '{CAP_CHANNEL}'"
        )) {
            eprintln!("token_binding cleanup failed (conversations): {e:#}");
        }
    }
}

#[test]
fn a_capability_delegation_dies_with_its_call() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let _ring = shared_ring();
    ensure_control_plane()?;
    ensure!(
        wait_for_deployment("capability-summarise", Duration::from_secs(120))
            == RolloutOutcome::Ready,
        "HARNESS_BROKEN: deployment/capability-summarise never became Ready"
    );
    let _cleanup = CapCleanup;
    let credential = seed_e2e_fixture_with_capability_and(
        CAP_CHANNEL,
        CAP_USER,
        &["capability:summarise", "capability:echo", "llm:messages"],
        &[
            ("summarise", SUMMARISE_ENDPOINT, &[]),
            ("echo", ECHO_ENDPOINT, &[]),
        ],
        &["--capability-uses", r#"summarise:{"llm":true}"#],
    )?;
    let principal = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{CAP_USER}'"
    ))?;
    ensure!(!principal.trim().is_empty(), "no user row for {CAP_USER}");
    let credential_file = write_temp_credential("tbcap", &credential);
    let _credential_guard = TempFile(credential_file.clone());
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &channel_http_binary()?,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        CAP_CHANNEL,
        &credential_file,
    )?;
    let summarise_pf = PortForward::start("capability-summarise", 8080)?;
    let broker_pf = PortForward::start("broker", 8443)?;

    // One turn, two calls: summarise (which calls the model with its delegation and returns) and a 9 s sleep that keeps the turn running.
    let text = format!(
        "CALL_TOOLS:{}",
        json!([
            {"name": "summarise__summarise", "input": {"text": "the quick brown fox"}},
            {"name": "echo__sleep_serial", "input": {"ms": 9000}}
        ])
    );
    let since = psql_scalar("SELECT now()")?.trim().to_string();
    let turn = adapter.say_in_background(NATIVE_USER, &unique("tb-conv"), &text, &unique("tb-key"));

    let principal = principal.trim().to_string();
    let token = wait_until(
        "the summarise capability to receive this turn's delegation",
        Duration::from_secs(60),
        Duration::from_millis(250),
        || {
            Ok(last_delegation(summarise_pf.local_port)?
                .filter(|t| jwt_sub(t).as_deref() == Some(principal.as_str())))
        },
        || "no delegation of this user yet".to_string(),
    )?;

    // The call returned within milliseconds; the delegation must be refused as ended while the turn still runs. Bounded poll: the call
    // may still be in flight for a moment.
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut accepted = 0usize;
    let (status, body) = loop {
        let (status, body) = messages_post(broker_pf.local_port, &token)?;
        if status != 200 {
            break (status, body);
        }
        accepted += 1;
        ensure!(
            Instant::now() < deadline,
            "the delegation was still accepted {accepted} times, 8 s after it was minted"
        );
        std::thread::sleep(Duration::from_millis(300));
    };
    ensure!(!turn.is_finished(), "the turn ended before the replay was refused, so the refusal proves nothing about the call");
    let message = body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    ensure!(
        status == 401,
        "a returned call's delegation was answered {status} {body} (accepted {accepted} first)"
    );
    ensure!(
        message.starts_with("call_ended"),
        "the refusal must be call_ended while the turn runs (turn_ended is the old behaviour): {body}"
    );

    // Control: the turn went on to its answer, and the call itself made its model call with the delegation while it ran (the gateway
    // records it as this user's usage via the capability). The reply text is not used: fake-llm renders only one tool result of a turn.
    turn.join()
        .map_err(|_| anyhow::anyhow!("the turn thread panicked"))??;
    let calls = psql_scalar(&format!(
        "SELECT count(*) FROM llm_usage WHERE source = 'gateway' AND via = 'capability:summarise' \
         AND principal = '{principal}' AND created_at >= '{since}'"
    ))?;
    ensure!(
        calls.trim() == "1",
        "the capability's model call did not complete inside the call: {calls:?} gateway usage rows for this user"
    );
    Ok(())
}
