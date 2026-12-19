// e2e/tests/replica_conversation_slots.rs
//
// Coordinator HA R7 (docs/specs/2026-12-11-v2-coordinator-ha.md): one conversation runs one turn at a time across replicas. A turn held
// in capability-echo's `sleep` tool is started through pod 0's adapter; a second message for the SAME conversation arrives through
// pod 1's adapter while the first runs. The second turn must wait as a `queued` row admitted by pod 1 (never a second `running`
// row), and once the first has ended it runs to `completed`, started after the first ended.
//
// The test switches the Deployment to two active replicas itself (`support::replicas::ensure_active_replicas`) and restores single
// mode when it ends, or runs as is on a profile made with `KUBECLAW_E2E_COORDINATOR_REPLICAS=2 ./cluster-up.sh`.
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it. Needs a Ready `deployment/capability-echo` and a
// coordinator image with migration 0114 (a `cluster-refresh.sh` after building the images).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`, like every suite in this directory.
mod support;

use std::time::Duration;

use anyhow::{bail, Context, Result};
use support::replicas::{ensure_active_replicas, instance_of_pod, port_forward_to_pod};
use support::*;

const USER: &str = "replica-slots-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const CHANNEL: &str = "replica-slots-http";
/// echo's longest sleep is 10 s: the second message must be admitted, and observed queued, inside that hold.
const HOLD: &str = r#"CALL_TOOL:echo__sleep:{"ms":10000}"#;

fn clean() {
    for sql in [
        format!("DELETE FROM turn WHERE channel_instance_id = '{CHANNEL}'"),
        format!("DELETE FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'"),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("replica_conversation_slots cleanup failed ({sql}): {e:#}");
        }
    }
}

struct CleanOnExit;
impl Drop for CleanOnExit {
    fn drop(&mut self) {
        clean();
    }
}

fn describe() -> String {
    format!(
        "rows {:?}",
        psql_scalar(&format!(
            "SELECT id || ' ' || state || ' ' || coalesce(end_reason, '-') || ' owner=' || owner_instance || ' admitted_by=' || coalesce(admitted_by::text, '-') || ' seq=' || queue_seq FROM turn WHERE channel_instance_id = '{CHANNEL}' ORDER BY queue_seq"
        ))
    )
}

fn count(conv: &str, state: &str) -> Result<u32> {
    let out = psql_scalar(&format!(
        "SELECT count(*) FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' AND state = '{state}'"
    ))?;
    out.trim()
        .parse()
        .with_context(|| format!("count of {state} rows was `{out}`"))
}

/// A column of the `n`th turn row (by `queue_seq`, 1-based) of the conversation; empty when there is no such row.
fn nth(conv: &str, n: u32, expr: &str) -> Result<String> {
    Ok(psql_scalar(&format!(
        "SELECT {expr} FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' AND kind <> 'maintenance' ORDER BY queue_seq OFFSET {} LIMIT 1",
        n - 1
    ))?
    .trim()
    .to_string())
}

#[test]
fn two_inbounds_on_two_replicas_for_one_conversation_serialise() -> Result<()> {
    ensure_control_plane()?;
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    // Declared first, so it is dropped last: single mode is restored after everything else is torn down.
    let replicas = ensure_active_replicas(2)?;
    assert_eq!(replicas.pods.len(), 2, "two coordinator pods expected");
    let _ring = shared_ring();
    let conv = unique("conv-slots");
    let credential = seed_e2e_fixture_with_capability(
        CHANNEL,
        USER,
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
    )?;
    let credential_file = write_temp_credential("replica-conversation-slots", &credential);
    clean();
    let _clean = CleanOnExit;

    // Both adapters and their port-forwards exist before the timed hold starts: the hold is only 10 s.
    let binary = channel_http_binary()?;
    let pf0 = port_forward_to_pod(&replicas.pods[0], 9000)?;
    let pf1 = port_forward_to_pod(&replicas.pods[1], 9000)?;
    let adapter0 = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf0.local_port),
        CHANNEL,
        &credential_file,
    )?;
    let adapter1 = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf1.local_port),
        CHANNEL,
        &credential_file,
    )?;
    let pod1_instance = instance_of_pod(&replicas.pods[1])?
        .with_context(|| format!("no live instance for pod {}", replicas.pods[1]))?;

    let first = adapter0.say_in_background(NATIVE_USER, &conv, HOLD, &unique("k-slot-1"));
    wait_until(
        "the first turn's row being `running`",
        Duration::from_secs(90),
        Duration::from_millis(250),
        || Ok((count(&conv, "running")? == 1).then_some(())),
        describe,
    )?;
    let second = adapter1.say_in_background(NATIVE_USER, &conv, "hello again", &unique("k-slot-2"));

    // The second turn is `queued` by pod 1 while the first still runs; at no poll are there two `running` rows.
    wait_until(
        "the second turn being `queued` and admitted by pod 1",
        Duration::from_secs(8),
        Duration::from_millis(100),
        || {
            let running = count(&conv, "running")?;
            assert!(
                running <= 1,
                "two running rows of one conversation: {}",
                describe()
            );
            let admitted = nth(&conv, 2, "state || ' ' || coalesce(admitted_by::text, '-')")?;
            Ok((admitted == format!("queued {pod1_instance}")).then_some(()))
        },
        describe,
    )?;
    assert_eq!(
        count(&conv, "running")?,
        1,
        "the first turn must still be running: {}",
        describe()
    );

    // Once the first ends the second runs to completion, and only then.
    let (done_first, done_second) = (
        first
            .join()
            .map_err(|_| anyhow::anyhow!("first adapter thread panicked"))?,
        second
            .join()
            .map_err(|_| anyhow::anyhow!("second adapter thread panicked"))?,
    );
    done_first.context("first message")?;
    done_second.context("second message")?;
    wait_until(
        "both turns ended, the second `completed`",
        Duration::from_secs(30),
        Duration::from_millis(250),
        || {
            assert!(
                count(&conv, "running")? <= 1,
                "two running rows: {}",
                describe()
            );
            let reason = nth(&conv, 2, "coalesce(end_reason, '-')")?;
            Ok((count(&conv, "ended")? == 2 && reason == "completed").then_some(()))
        },
        describe,
    )?;
    let ordered = nth(
        &conv,
        2,
        &format!(
            "started_at >= (SELECT ended_at FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' AND kind <> 'maintenance' ORDER BY queue_seq LIMIT 1)"
        ),
    )?;
    assert_eq!(
        ordered,
        "t",
        "the second turn must start after the first ended: {}",
        describe()
    );
    Ok(())
}
