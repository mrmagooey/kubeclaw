// e2e/tests/restart_recovery.rs
//
// Durable turns (docs/specs/2026-11-30-v2-durable-turns.md T7, T6, T16): the coordinator pod is FORCE-DELETED (no drain, no
// SIGTERM handling, no released leases) while a turn runs and a second message of the same conversation waits in the queue.
// The replacement pod must (a) end the interrupted turn under its ORIGINAL turn id with `coordinator_restarted`, and (c) run the
// queued message (original turn id, normal End with the model's reply).
//
// The channel is the real `reference/channel-http` adapter, which declares `acks`, so this covers the acks path of T7 (the End is
// stored in `channel_outbound` and resent when an adapter attaches) -- (b) of the plan. There is NO non-acks fixture: every
// channel-http instance is an acks instance (reference/channel-http `Config::register`), and the other adapters need external
// servers (IRC, Matrix) or are not driven by the harness; the non-acks buffer-and-send-on-attach path is covered by the
// coordinator integration tests (`tests/turn_recovery.rs`).
//
// The turn is held open with the fake LLM's `DELAY_MS:<n>` directive. The old adapter's port-forward dies with the old pod, so the
// test drops the adapter and attaches a fresh one (same instance id) to the new pod: the Ends then arrive with no waiting request
// and land in `GET /unsolicited`. The old pod's lease (60 s) is not released by a force delete, so recovery of the running turn
// happens once the lease lapses (startup pass, else the 30 s `turn_recovery` loop): the test budgets 180 s for it.
//
// Runs on any shard (a force delete only touches the cluster of the shard running it; cluster files run one at a time).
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
/// Long enough to outlive the pod deletion and the replacement's start; the old fake-llm connection is dropped with the pod.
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
        clean();
    }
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
fn a_force_deleted_coordinator_ends_the_running_turn_coordinator_restarted_and_runs_the_queued_message(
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
    eprintln!("turn A {a_id} running, turn B {b_id} queued; force-deleting the coordinator pod");

    // Force-delete: no SIGTERM drain, no released leases. The old adapter's port-forward goes with the pod.
    let old = coordinator_pods()?;
    ensure_exactly_one(&old)?;
    kubectl(&[
        "-n",
        NAMESPACE,
        "delete",
        "pod",
        "-l",
        "app=coordinator",
        "--grace-period=0",
        "--force",
        "--wait=false",
    ])?;
    drop(adapter);
    drop(pf);
    join_quietly(a);
    join_quietly(b);

    // The replacement: a differently named pod, the only one, Ready. Leave the cluster stable for whatever runs next.
    wait_until(
        "a replacement coordinator pod, alone and Ready",
        Duration::from_secs(180),
        Duration::from_secs(2),
        || {
            let pods = coordinator_pods()?;
            if pods.len() != 1 || pods[0] == old[0] {
                return Ok(None);
            }
            let ready = kubectl(&[
                "-n",
                NAMESPACE,
                "--request-timeout=10s",
                "get",
                "pod",
                &pods[0],
                "-o",
                "jsonpath={.status.conditions[?(@.type==\"Ready\")].status}",
            ])?;
            Ok((ready.trim() == "True").then_some(()))
        },
        || format!("pods {:?} (old {:?})", coordinator_pods(), old),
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

    // (a) The interrupted turn's End carries its ORIGINAL turn id and `coordinator_restarted`. The old pod's lease (60 s) has to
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
        Duration::from_secs(120),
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

fn ensure_exactly_one(pods: &[String]) -> Result<()> {
    if pods.len() != 1 {
        bail!("expected exactly one coordinator pod before the force delete, found {pods:?}");
    }
    Ok(())
}
