// e2e/tests/restart_recovery.rs
//
// Durable turns (docs/specs/2026-11-30-v2-durable-turns.md T7, T6, T16): the coordinator CONTAINER is SIGKILLed in place (a real
// crash: no SIGTERM, no drain, no released leases) while a turn runs and a second message of the same conversation waits in the
// queue. (A `kubectl delete pod --force` is NOT a crash: kubelet still SIGTERMs the old container and the coordinator drains.) The
// restarted container, in the SAME pod (restartCount increments), must (a) end the interrupted turn under its ORIGINAL turn id with `coordinator_restarted`, and (c) run the
// queued message (original turn id, normal End with the model's reply).
//
// The channel is the real `reference/channel-http` adapter, which declares `acks`, so this covers the acks path of T7 (the End is
// stored in `channel_outbound` and resent when an adapter attaches) -- (b) of the plan. There is NO non-acks fixture: every
// channel-http instance is an acks instance (reference/channel-http `Config::register`), and the other adapters need external
// servers (IRC, Matrix) or are not driven by the harness; the non-acks buffer-and-send-on-attach path is covered by the
// coordinator integration tests (`tests/turn_recovery.rs`).
//
// The turn is held open with the fake LLM's `DELAY_MS:<n>` directive. The old adapter's port-forward dies with the killed container, so the
// test drops the adapter and attaches a fresh one (same instance id) to the new pod: the Ends then arrive with no waiting request
// and land in `GET /unsolicited`. The killed process's leases (60 s) are not released, so recovery of its running AND queued rows
// happens once they lapse (startup pass, else the 30 s `turn_recovery` loop): the test budgets 180 s for each.
//
// Runs on any shard (the kill only touches the cluster of the shard running it; cluster files run one at a time).
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it. It needs a cluster whose coordinator image
// carries migration 0091 and the T3 recovery (a `cluster-refresh.sh` after building the images).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`, like every suite in this directory.
mod support;

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use support::*;

const USER: &str = "restart-recovery-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "restart-recovery-http";
/// Long enough to outlive the kill and the restarted container's start; the old fake-llm connection is dropped with the process.
const HOLD: &str = "DELAY_MS:120000";

/// Removes this instance's durable rows and stored Ends before and after, so a crashed earlier run cannot satisfy a poll.
fn clean() {
    for sql in [
        format!("DELETE FROM turn WHERE channel_instance_id = '{CHANNEL}'"),
        format!("DELETE FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'"),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("restart_recovery cleanup failed ({sql}): {e:#}");
        }
    }
}

struct CleanOnExit;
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
        clean();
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

fn turn_ids(conv: &str, state: &str) -> Result<Vec<String>> {
    let out = psql_scalar(&format!(
        "SELECT id FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' AND state = '{state}' ORDER BY created_at"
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

#[test]
fn a_killed_coordinator_ends_the_running_turn_coordinator_restarted_and_runs_the_queued_message(
) -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    let conv = unique("conv-restart");
    let credential = seed_e2e_fixture(CHANNEL, USER, &[], &[])?;
    let credential_file = write_temp_credential("restart-recovery", &credential);
    clean();
    let _clean = CleanOnExit;

    let binary = channel_http_binary()?;
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        CHANNEL,
        &credential_file,
    )?;

    // A holds the slot (the fake LLM holds its reply); B is posted only once A's row is `running`, and the kill only once B's
    // row is `queued`: the arrival state is observed, not assumed.
    let a = adapter.say_in_background(
        NATIVE_USER,
        &conv,
        &format!("{HOLD} first message"),
        &unique("k-a"),
    );
    let a_id = wait_until(
        "the first turn's durable row being `running`",
        Duration::from_secs(90),
        Duration::from_millis(500),
        || Ok(turn_ids(&conv, "running")?.into_iter().next()),
        || {
            format!(
                "running {:?}, queued {:?}",
                turn_ids(&conv, "running"),
                turn_ids(&conv, "queued")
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
        || Ok(turn_ids(&conv, "queued")?.into_iter().next()),
        || {
            format!(
                "running {:?}, queued {:?}",
                turn_ids(&conv, "running"),
                turn_ids(&conv, "queued")
            )
        },
    )?;
    eprintln!("turn A {a_id} running, turn B {b_id} queued; killing the coordinator container");

    // SIGKILL in place: no SIGTERM drain, no released leases (see the header). The old adapter's port-forward dies with the
    // container's connections.
    let before = coordinator_state()?;
    if !before.ready {
        bail!(
            "the coordinator pod {} is not Ready before the kill",
            before.pod
        );
    }
    kill_container(&before.container_id)?;
    drop(adapter);
    drop(pf);
    join_quietly(a);
    join_quietly(b);

    // The same pod, a new container: restartCount up and Ready again. Leave the cluster stable for whatever runs next.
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

    // A fresh adapter attaches (same instance id) to the new pod; the stored Ends are redelivered to it.
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        CHANNEL,
        &credential_file,
    )?;

    // (a) The interrupted turn's End carries its ORIGINAL turn id and `coordinator_restarted`. The killed process's lease (60 s) has to
    // lapse first, hence the budget.
    let describe = || {
        format!(
            "unsolicited {:?}; rows {:?}\nadapter log:\n{}",
            adapter.unsolicited(),
            psql_scalar(&format!(
                "SELECT id || ' ' || kind || ' ' || state || ' ' || coalesce(end_reason, '-') FROM turn WHERE channel_instance_id = '{CHANNEL}' ORDER BY created_at"
            )),
            adapter.log()
        )
    };
    let a_end = wait_until(
        "the interrupted turn's End (coordinator_restarted) reaching the re-attached adapter",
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
    let err = a_end["error"]
        .as_str()
        .ok_or_else(|| anyhow!("the interrupted turn's End carries no error: {a_end}"))?;
    assert!(
        err.contains("coordinator_restarted"),
        "End error for the original turn id: {a_end}"
    );
    assert_eq!(
        psql_scalar(&format!(
            "SELECT state || '/' || coalesce(end_reason, '-') FROM turn WHERE id = '{a_id}'"
        ))?,
        "ended/interrupted",
        "the interrupted turn's row"
    );

    // (c) The queued message ran after the restart under its original turn id, with a normal End carrying the model's reply.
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
        "the resumed turn ends normally: {b_end}"
    );
    assert!(
        b_end["text"]
            .as_str()
            .is_some_and(|t| !t.is_empty() && !t.contains("coordinator_restarted")),
        "the resumed turn carries the model's reply: {b_end}"
    );
    wait_until(
        "the resumed turn's row ended `completed`",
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
    // The adapter acked both Ends: nothing is left pending in the outbox.
    wait_until(
        "the stored Ends acked",
        Duration::from_secs(60),
        Duration::from_secs(2),
        || {
            let n = psql_scalar(&format!("SELECT count(*) FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}' AND state = 'pending'"))?;
            Ok((n == "0").then_some(()))
        },
        || {
            format!(
                "{:?}",
                psql_scalar(&format!(
                    "SELECT state FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'"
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
    Ok(())
}
