// e2e/tests/restart_recovery.rs
//
// Turn resume (docs/specs/2026-12-01-v2-turn-resume.md section 18, extending durable turns, docs/specs/2026-11-30-v2-durable-turns.md): a
// turn that was `running` when the coordinator died is CONTINUED after the restart, under its ORIGINAL turn id, from its durable
// transcript. Startup recovery claims every `running` row of a dead owner (its instance row stopped or silent, or its instance lock free) whatever its lease, so recovery is immediate (no lease to wait out).
//
// The turn is held inside a tool call, not in the model: the fake LLM answers `CALL_TOOL:echo__sleep:{"ms":10000}` with a `tool_use`
// for capability-echo's `sleep` tool (10 s is echo's maximum, under the 120 s capability call timeout), and the interruption lands
// while that call is dangling (the assistant row with the `tool_use` is stored, its `tool` row is not). The fake LLM's `DELAY_MS` hold
// cannot serve here: a resumed turn repeats the model request, so the hold would repeat. On resume the dangling call is closed with
// "The coordinator restarted while this tool call was in progress; it may or may not have completed. Check before repeating it." and
// the model (the fake LLM's ordinary tool-result rule) answers with the result it received.
//
// Two interruptions, each its own test:
//   (1) SIGKILL of the coordinator CONTAINER in place (`minikube ssh -- docker kill`: no SIGTERM, no drain, no released leases; a
//       `kubectl delete pod --force` is NOT a crash, kubelet still SIGTERMs the container). A second message of the same conversation
//       waits in the queue and must run AFTER the resumed turn.
//   (2) `kubectl rollout restart deployment/coordinator` (SIGTERM drain: running rows stay `running`, leases are released): the
//       turn is resumed on the new pod. A second message of the same conversation waits in the queue through the drain: the queued
//       inbound row is LEFT `queued` for the next process (no release, no `turn_error` End; docs/specs/2026-12-02-v2-runtime-safety.md
//       section 2) and runs on the new pod under its original turn id AFTER the resumed turn, with a normal End. This holds because the
//       e2e coordinator keeps the default `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS` (900, above the 120 s margin; no overlay sets it) and
//       the message is young.
//
// The channel is the real `reference/channel-http` adapter, which declares `acks`, so this is the acks path (the End is stored in
// `channel_outbound` and resent when an adapter attaches). The old adapter's port-forward dies with the old process, so the test drops
// the adapter and attaches a fresh one (same instance id) to the new pod: the Ends then arrive with no waiting request and land in
// `GET /unsolicited`. There is no non-acks fixture; the non-acks path and the crash before the input commit (`coordinator_restarted`)
// are covered by the coordinator integration tests (`tests/turn_resume.rs`, `tests/turn_recovery.rs`).
//
// The rollout flow relies on deploy strategy Recreate (deploy/base/coordinator.yaml): the old pod is stopped before the new one starts,
// so the old process has drained and released its leases before the new process's startup recovery runs, and never two coordinators
// run turns of one conversation at once. With RollingUpdate the new pod would claim rows its predecessor still serves.
//
// Timing: the 10 s tool call must still be in flight at the interruption. If it finished first (a slow harness), the turn completed
// normally, never needed a resume (`resume_count` 0), and the assertions below would fail misleadingly; the test then fails with a
// `HARNESS_SLOW` message instead.
//
// Runs on any shard (the restart only touches the cluster of the shard running it; cluster files run one at a time).
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it. It needs a cluster whose coordinator image carries
// migration 0093 and the turn resume (a `cluster-refresh.sh` after building the images) and a Ready `deployment/capability-echo`.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`, like every suite in this directory.
mod support;

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use support::*;

const USER: &str = "restart-recovery-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
/// One channel instance per test, so a test's cleanup and polls never touch the other's rows.
const CHANNEL_KILL: &str = "restart-recovery-http";
const CHANNEL_ROLLOUT: &str = "restart-recovery-rollout-http";
/// A single `sleep` call of echo's maximum (10 s): the turn is held in the TOOL, which a resume does not repeat (the call is closed
/// with the "may or may not have completed" text) and the model request is not delayed.
const HOLD: &str = r#"CALL_TOOL:echo__sleep:{"ms":10000}"#;
const MAY_OR_MAY_NOT: &str = "may or may not have completed";

/// Removes this instance's durable rows and stored Ends before and after, so a crashed earlier run cannot satisfy a poll.
fn clean(channel: &str) {
    for sql in [
        format!("DELETE FROM turn WHERE channel_instance_id = '{channel}'"),
        format!("DELETE FROM channel_outbound WHERE channel_instance_id = '{channel}'"),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("restart_recovery cleanup failed ({sql}): {e:#}");
        }
    }
}

struct CleanOnExit(&'static str);
impl Drop for CleanOnExit {
    fn drop(&mut self) {
        // A test that failed mid-way may leave the coordinator restarting: give it a short while to be Ready again, so whatever runs
        // next finds a working cluster.
        let ready = wait_until(
            "the coordinator pod Ready again",
            Duration::from_secs(120),
            Duration::from_secs(2),
            || Ok(coordinator_state().ok().filter(|s| s.ready).map(|_| ())),
            || {
                format!(
                    "{:?}",
                    coordinator_state().map(|s| (s.pod, s.restarts, s.ready))
                )
            },
        );
        if let Err(e) = ready {
            eprintln!("restart_recovery cleanup: {e:#}");
        }
        clean(self.0);
    }
}

/// The one coordinator pod's name, its container's id (runtime prefix stripped), restart count and Ready condition.
struct CoordinatorState {
    pod: String,
    container_id: String,
    restarts: u32,
    ready: bool,
}

fn coordinator_state() -> Result<CoordinatorState> {
    let pods = coordinator_pods()?;
    if pods.len() != 1 {
        bail!("expected exactly one coordinator pod, found {pods:?}");
    }
    let pod = pods[0].clone();
    let field = |path: &str| -> Result<String> {
        Ok(kubectl(&[
            "-n",
            NAMESPACE,
            "--request-timeout=10s",
            "get",
            "pod",
            &pod,
            "-o",
            &format!("jsonpath={path}"),
        ])?
        .trim()
        .to_string())
    };
    let raw_id = field("{.status.containerStatuses[?(@.name==\"coordinator\")].containerID}")?;
    let container_id = raw_id.rsplit("://").next().unwrap_or_default().to_string();
    let restarts_raw =
        field("{.status.containerStatuses[?(@.name==\"coordinator\")].restartCount}")?;
    let restarts = restarts_raw
        .parse()
        .map_err(|e| anyhow!("coordinator restartCount {restarts_raw:?} is not a number: {e}"))?;
    let ready = field("{.status.conditions[?(@.type==\"Ready\")].status}")? == "True";
    Ok(CoordinatorState {
        pod,
        container_id,
        restarts,
        ready,
    })
}

/// SIGKILLs the coordinator container in place, through the cluster node. The node runs docker (the harness inspects images with
/// `minikube ssh -- docker image inspect`), so `docker kill` is a SIGKILL at once; `crictl stop --timeout 0` is the fallback for a
/// containerd node. The container id is hex only (checked), so the remote command line carries nothing else.
fn kill_container(container_id: &str) -> Result<()> {
    if container_id.is_empty() || !container_id.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("unexpected container id {container_id:?}");
    }
    let remote_cmd =
        format!("sudo docker kill {container_id} || sudo crictl stop --timeout 0 {container_id}");
    let out = std::process::Command::new("timeout")
        .args([
            "60",
            "minikube",
            "-p",
            &kube_context(),
            "ssh",
            "--",
            &remote_cmd,
        ])
        .output()?;
    if !out.status.success() {
        bail!(
            "killing the coordinator container failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

fn coordinator_pods() -> Result<Vec<String>> {
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "--request-timeout=10s",
        "get",
        "pods",
        "-l",
        "app=coordinator",
        "-o",
        "jsonpath={.items[*].metadata.name}",
    ])?;
    Ok(out.split_whitespace().map(str::to_string).collect())
}

fn turn_ids(channel: &str, conv: &str, state: &str) -> Result<Vec<String>> {
    let out = psql_scalar(&format!(
        "SELECT id FROM turn WHERE channel_instance_id = '{channel}' AND conversation_ref = '{conv}' AND state = '{state}' ORDER BY created_at"
    ))?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

fn join_quietly(h: std::thread::JoinHandle<Result<String>>) {
    // The old adapter died with its port-forward: the request's result (an error or a truncated stream) is not what is tested.
    let _ = h.join();
}

/// The `echo` capability the held tool call needs: Ready, with the pods' DNS name resolvable.
fn echo_ready() -> Result<()> {
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    Ok(())
}

/// `(assistant rows carrying a tool_use, tool rows)` of the conversation: the turn is inside its tool call while the first is 1 and
/// the second 0.
fn tool_progress(conv: &str) -> Result<(String, String)> {
    let uses = psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = 'assistant' AND m.content::text LIKE '%tool_use%'"
    ))?;
    let results = psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = 'tool'"
    ))?;
    Ok((uses.trim().to_string(), results.trim().to_string()))
}

enum Interruption {
    /// SIGKILL of the container in place, with a second message queued behind the running turn.
    Kill,
    /// `kubectl rollout restart deployment/coordinator` (SIGTERM), with a second message queued behind the running turn.
    RolloutRestart,
}

/// The shared flow: a turn is held in a tool call, the coordinator is interrupted, and after the restart the turn resumes under its
/// own id with a normal End that carries the dangling call's close text. Returns once everything is asserted.
fn resumed_turn_flow(channel: &'static str, interruption: Interruption) -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    let _ring = shared_ring();
    let conv = unique("conv-resume");
    let credential = seed_e2e_fixture_with_capability(
        channel,
        USER,
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
    )?;
    let credential_file = write_temp_credential("restart-recovery", &credential);
    clean(channel);
    let _clean = CleanOnExit(channel);

    let binary = channel_http_binary()?;
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        channel,
        &credential_file,
    )?;

    // A runs and is held in its tool call; B is posted once A's row is `running` and the interruption only once B's row is
    // `queued` and A's tool call is dangling: the arrival state is observed, not assumed.
    let a = adapter.say_in_background(NATIVE_USER, &conv, HOLD, &unique("k-a"));
    let a_id = wait_until(
        "the first turn's durable row being `running`",
        Duration::from_secs(90),
        Duration::from_millis(500),
        || Ok(turn_ids(channel, &conv, "running")?.into_iter().next()),
        || {
            format!(
                "running {:?}, queued {:?}",
                turn_ids(channel, &conv, "running"),
                turn_ids(channel, &conv, "queued")
            )
        },
    )?;
    let b = adapter.say_in_background(
        NATIVE_USER,
        &conv,
        "second message after the restart",
        &unique("k-b"),
    );
    let b_id = wait_until(
        "the second message's durable row being `queued`",
        Duration::from_secs(60),
        Duration::from_millis(500),
        || Ok(turn_ids(channel, &conv, "queued")?.into_iter().next()),
        || {
            format!(
                "running {:?}, queued {:?}",
                turn_ids(channel, &conv, "running"),
                turn_ids(channel, &conv, "queued")
            )
        },
    )?;
    // The tool call is dangling: its `tool_use` is stored and its result is not. (The sleep lasts 10 s; this is reached within one.)
    wait_until(
        "the turn being inside its tool call (tool_use stored, no tool row)",
        Duration::from_secs(30),
        Duration::from_millis(200),
        || {
            let (uses, results) = tool_progress(&conv)?;
            if results != "0" {
                bail!("HARNESS_SLOW: the 10 s tool call finished before the interruption ({uses} tool_use rows, {results} tool rows)");
            }
            Ok((uses == "1").then_some(()))
        },
        || format!("{:?}", tool_progress(&conv)),
    )?;
    eprintln!("turn A {a_id} is inside its tool call (B {b_id}); interrupting the coordinator");

    let before = coordinator_state()?;
    if !before.ready {
        bail!(
            "the coordinator pod {} is not Ready before the interruption",
            before.pod
        );
    }
    // Re-checked just before the interruption: the pod state read above takes time, and the call lasts only 10 s.
    let (uses, results) = tool_progress(&conv)?;
    if results != "0" {
        bail!("HARNESS_SLOW: the 10 s tool call finished before the interruption ({uses} tool_use rows, {results} tool rows)");
    }
    match interruption {
        Interruption::Kill => {
            // SIGKILL in place: no SIGTERM drain, no released leases (see the header).
            kill_container(&before.container_id)?;
            drop(adapter);
            drop(pf);
            join_quietly(a);
            join_quietly(b);
            // The same pod, a new container: restartCount up and Ready again.
            wait_until(
                "the coordinator container restarted and Ready",
                Duration::from_secs(180),
                Duration::from_secs(2),
                || {
                    let now = coordinator_state()?;
                    Ok((now.restarts > before.restarts && now.ready).then_some(()))
                },
                || {
                    format!(
                        "{:?}",
                        coordinator_state().map(|s| (s.pod, s.restarts, s.ready))
                    )
                },
            )?;
            wait_for_rollout_stable(
                "coordinator",
                "app=coordinator",
                Duration::from_secs(120),
                Duration::from_secs(60),
            )?;
        }
        Interruption::RolloutRestart => {
            // SIGTERM: the old pod drains, leaves the running row `running` and releases its leases; a NEW pod starts.
            drop(adapter);
            drop(pf);
            restart_deployment_and_wait_stable("coordinator", "app=coordinator")?;
            join_quietly(a);
            join_quietly(b);
            let now = coordinator_state()?;
            if now.pod == before.pod {
                bail!("the rollout restart kept pod {}", now.pod);
            }
        }
    }

    // A fresh adapter attaches (same instance id) to the new coordinator; the stored Ends are redelivered to it.
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        channel,
        &credential_file,
    )?;
    let describe = || {
        format!(
            "unsolicited {:?}; rows {:?}\nadapter log:\n{}",
            adapter.unsolicited(),
            psql_scalar(&format!(
                "SELECT id || ' ' || kind || ' ' || state || ' ' || coalesce(end_reason, '-') || ' resumes=' || resume_count FROM turn WHERE channel_instance_id = '{channel}' ORDER BY created_at"
            )),
            adapter.log()
        )
    };

    // The turn resumed on its ORIGINAL turn id: a normal End (not `coordinator_restarted`) with the model's answer to the dangling
    // call's close text.
    let a_end = wait_until(
        "the resumed turn's End reaching the re-attached adapter",
        Duration::from_secs(180),
        Duration::from_secs(2),
        || {
            Ok(adapter
                .unsolicited()?
                .into_iter()
                .find(|e| e["turn_id"] == a_id.as_str()))
        },
        describe,
    )?;
    // A turn that was never interrupted mid-call (the tool call finished before the kill): no takeover, and its tool row holds the real
    // result. That is a slow harness, not a resume failure.
    let resumes = psql_scalar(&format!(
        "SELECT resume_count FROM turn WHERE id = '{a_id}'"
    ))?;
    let close_rows = psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = 'tool' AND m.content::text LIKE '%{MAY_OR_MAY_NOT}%'"
    ))?;
    if resumes.trim() == "0" && tool_progress(&conv)?.1 == "1" && close_rows.trim() == "0" {
        bail!("HARNESS_SLOW: the tool call completed before the interruption (resume_count 0, the tool row holds a real result, not the close text); the turn was never resumed");
    }
    assert!(
        a_end["error"].is_null(),
        "the resumed turn ends normally, not coordinator_restarted: {a_end}"
    );
    let a_text = a_end["text"].as_str().unwrap_or_default();
    assert!(
        a_text.contains(MAY_OR_MAY_NOT),
        "the reply carries the dangling call's close text: {a_end}"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT state || '/' || coalesce(end_reason, '-') || '/' || resume_count FROM turn WHERE id = '{a_id}'"
        ))?,
        "ended/completed/1",
        "the resumed turn's row: one takeover, completed"
    );
    // The dangling call was closed in the transcript with the may-or-may-not text, not run again: one tool_use, one tool row.
    assert_eq!(
        tool_progress(&conv)?.1,
        "1",
        "exactly one tool row (the dangling call's close)"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
             WHERE c.conversation_ref = '{conv}' AND m.role = 'tool' AND m.content::text LIKE '%{MAY_OR_MAY_NOT}%'"
        ))?
        .trim(),
        "1",
        "the tool row holds the close text"
    );
    // No second turn row was created for A.
    assert_eq!(
        psql_scalar(&format!(
            "SELECT count(*) FROM turn WHERE channel_instance_id = '{channel}' AND conversation_ref = '{conv}' AND id = '{a_id}'"
        ))?
        .trim(),
        "1"
    );

    {
        // The queued message ran AFTER the resumed turn, under its original turn id, with a normal End.
        let b_end = wait_until(
            "the queued message's End reaching the re-attached adapter",
            Duration::from_secs(180),
            Duration::from_secs(2),
            || {
                Ok(adapter
                    .unsolicited()?
                    .into_iter()
                    .find(|e| e["turn_id"] == b_id.as_str()))
            },
            describe,
        )?;
        assert!(
            b_end["error"].is_null(),
            "the queued turn ends normally: {b_end}"
        );
        assert!(
            b_end["text"]
                .as_str()
                .is_some_and(|t| !t.is_empty() && !t.contains("coordinator_restarted")),
            "the queued turn carries the model's reply: {b_end}"
        );
        wait_until(
            "the queued turn's row ended `completed`",
            Duration::from_secs(30),
            Duration::from_secs(1),
            || {
                let s = psql_scalar(&format!(
                    "SELECT state || '/' || coalesce(end_reason, '-') FROM turn WHERE id = '{b_id}'"
                ))?;
                Ok((s == "ended/completed").then_some(()))
            },
            || {
                psql_scalar(&format!(
                    "SELECT state || '/' || coalesce(end_reason, '-') FROM turn WHERE id = '{b_id}'"
                ))
                .unwrap_or_default()
            },
        )?;
        assert_eq!(
            psql_scalar(&format!(
                "SELECT (SELECT ended_at FROM turn WHERE id = '{b_id}') >= (SELECT ended_at FROM turn WHERE id = '{a_id}')"
            ))?
            .trim(),
            "t",
            "the queued turn ended after the resumed one"
        );
    }
    // The adapter acked every End: nothing is left pending in the outbox.
    wait_until(
        "the stored Ends acked",
        Duration::from_secs(60),
        Duration::from_secs(2),
        || {
            let n = psql_scalar(&format!("SELECT count(*) FROM channel_outbound WHERE channel_instance_id = '{channel}' AND state = 'pending'"))?;
            Ok((n == "0").then_some(()))
        },
        || {
            format!(
                "{:?}",
                psql_scalar(&format!(
                    "SELECT state FROM channel_outbound WHERE channel_instance_id = '{channel}'"
                ))
            )
        },
    )?;
    // The conversation still works after the restart.
    let reply = adapter.say(NATIVE_USER, &conv, "hello after recovery", &unique("k-c"))?;
    assert!(
        !reply.is_empty() && !reply.contains("turn_error"),
        "{reply}"
    );
    drop(pf);
    Ok(())
}

#[test]
fn a_killed_coordinator_resumes_the_running_turn_under_its_id_and_then_runs_the_queued_message(
) -> Result<()> {
    resumed_turn_flow(CHANNEL_KILL, Interruption::Kill)
}

#[test]
fn a_rollout_restart_resumes_the_running_turn_on_the_new_pod() -> Result<()> {
    resumed_turn_flow(CHANNEL_ROLLOUT, Interruption::RolloutRestart)
}
