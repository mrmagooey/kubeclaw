// e2e/tests/replica_recovery.rs
//
// Coordinator HA R3 (docs/specs/2026-12-11-v2-coordinator-ha.md): with TWO active coordinator replicas, a turn whose owner replica is
// SIGKILLed mid tool call is resumed by the PEER under its ORIGINAL turn id, at once (the dead owner's lease is not waited out; the
// takeover bumps `execution`, which fences the dead owner). The turn is held in capability-echo's `sleep` tool exactly as in
// `restart_recovery.rs` (the dangling call is closed with the "may or may not have completed" text on resume).
//
// The test switches the Deployment to two active replicas itself (`support::replicas::ensure_active_replicas`) and restores single
// mode when it ends, or runs as is on a profile made with `KUBECLAW_E2E_COORDINATOR_REPLICAS=2 ./cluster-up.sh`. The adapter attaches
// straight to pod 0 and the owner is read from the turn row (`turn_owner_pod`), never assumed from the Service. After the kill the
// killed pod's restarted container may win the race for the row: only that the new owner differs from the old one is asserted.
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it. Needs a Ready `deployment/capability-echo` and a
// coordinator image with the dead-owner recovery (a `cluster-refresh.sh` after building the images).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`, like every suite in this directory.
mod support;

use std::time::Duration;

use anyhow::{bail, Result};
use support::replicas::{
    ensure_active_replicas, kill_container, pod_container_id, port_forward_to_pod, turn_owner_pod,
};
use support::*;

const USER: &str = "replica-recovery-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const CHANNEL: &str = "replica-recovery-http";
/// A single `sleep` call of echo's maximum (10 s): the turn is held in the TOOL, which a resume does not repeat.
const HOLD: &str = r#"CALL_TOOL:echo__sleep:{"ms":10000}"#;
const MAY_OR_MAY_NOT: &str = "may or may not have completed";

fn clean() {
    for sql in [
        format!("DELETE FROM turn WHERE channel_instance_id = '{CHANNEL}'"),
        format!("DELETE FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'"),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("replica_recovery cleanup failed ({sql}): {e:#}");
        }
    }
}

struct CleanOnExit;
impl Drop for CleanOnExit {
    fn drop(&mut self) {
        clean();
    }
}

/// The `echo` capability the held tool call needs: Ready, with the pods' DNS name resolvable.
fn echo_ready() -> Result<()> {
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    Ok(())
}

/// `(assistant rows carrying a tool_use, tool rows)` of the conversation.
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

fn turn_field(conv: &str, expr: &str, state: Option<&str>) -> Result<String> {
    let state = state
        .map(|s| format!(" AND state = '{s}'"))
        .unwrap_or_default();
    Ok(psql_scalar(&format!(
        "SELECT {expr} FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}'{state} ORDER BY created_at LIMIT 1"
    ))?
    .trim()
    .to_string())
}

#[test]
fn a_killed_owner_replica_s_turn_is_resumed_by_its_peer_under_its_id() -> Result<()> {
    ensure_control_plane()?;
    echo_ready()?;
    // Declared first, so it is dropped last: single mode is restored after everything else is torn down.
    let replicas = ensure_active_replicas(2)?;
    let _ring = shared_ring();
    let conv = unique("conv-replica");
    let credential = seed_e2e_fixture_with_capability(
        CHANNEL,
        USER,
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
    )?;
    let credential_file = write_temp_credential("replica-recovery", &credential);
    clean();
    let _clean = CleanOnExit;

    let binary = channel_http_binary()?;
    let owner_pod = replicas.pods[0].clone();
    let peer_pod = replicas.pods[1].clone();
    let pf = port_forward_to_pod(&owner_pod, 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        CHANNEL,
        &credential_file,
    )?;

    let a = adapter.say_in_background(NATIVE_USER, &conv, HOLD, &unique("k-a"));
    let describe = || {
        format!(
            "rows {:?}",
            psql_scalar(&format!(
                "SELECT id || ' ' || state || ' ' || coalesce(end_reason, '-') || ' owner=' || owner_instance || ' resumes=' || resume_count FROM turn WHERE channel_instance_id = '{CHANNEL}' ORDER BY created_at"
            ))
        )
    };
    let turn_id = wait_until(
        "the turn's durable row being `running`",
        Duration::from_secs(90),
        Duration::from_millis(500),
        || {
            let id = turn_field(&conv, "id", Some("running"))?;
            Ok((!id.is_empty()).then_some(id))
        },
        describe,
    )?;
    // The owner is read from the row; pod 0 was only the adapter's entry point.
    let first_owner_pod = wait_until(
        "the turn's owner mapping to a pod",
        Duration::from_secs(30),
        Duration::from_millis(500),
        || turn_owner_pod(&turn_id),
        describe,
    )?;
    if first_owner_pod != owner_pod {
        bail!("the turn on pod {owner_pod} is owned by {first_owner_pod}; the adapter's entry pod must own it");
    }
    wait_until(
        "the turn being inside its tool call (tool_use stored, no tool row)",
        Duration::from_secs(30),
        Duration::from_millis(200),
        || {
            let (uses, results) = tool_progress(&conv)?;
            if results != "0" {
                bail!("HARNESS_SLOW: the 10 s tool call finished before the kill ({uses} tool_use rows, {results} tool rows)");
            }
            Ok((uses == "1").then_some(()))
        },
        || format!("{:?}", tool_progress(&conv)),
    )?;
    let old_owner = turn_field(&conv, "owner_instance::text", None)?;
    let lease = turn_field(&conv, "lease_until::text", None)?;
    eprintln!("turn {turn_id} is inside its tool call on {owner_pod} (instance {old_owner}, lease until {lease}); killing it");
    let (uses, results) = tool_progress(&conv)?;
    if results != "0" {
        bail!("HARNESS_SLOW: the 10 s tool call finished before the kill ({uses} tool_use rows, {results} tool rows)");
    }
    kill_container(&pod_container_id(&owner_pod)?)?;
    drop(adapter);
    drop(pf);
    // The old adapter died with its port-forward: its request's result is not what is tested.
    let _ = a.join();

    // The peer's adapter (same instance id) receives the stored End.
    let pf = port_forward_to_pod(&peer_pod, 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        CHANNEL,
        &credential_file,
    )?;

    let new_owner = wait_until(
        "the turn's owner_instance changing",
        Duration::from_secs(120),
        Duration::from_secs(1),
        || {
            let now = turn_field(&conv, "owner_instance::text", None)?;
            if now == old_owner
                && tool_progress(&conv)?.1 != "0"
                && turn_field(&conv, "resume_count::text", None)? == "0"
            {
                bail!("HARNESS_SLOW: the tool call finished before the kill took effect (tool row stored, resume_count 0); the turn was never taken over");
            }
            Ok((!now.is_empty() && now != old_owner).then_some(now))
        },
        describe,
    )?;
    // Taken over before the dead owner's lease ran out: the lease is not waited out.
    assert_eq!(
        psql_scalar(&format!("SELECT now() < '{lease}'::timestamptz"))?.trim(),
        "t",
        "the takeover was detected before the lease lapsed ({lease})"
    );
    let resumed_by = turn_owner_pod(&turn_id)?;
    eprintln!("turn {turn_id} resumed by instance {new_owner} on pod {resumed_by:?} (killed pod was {owner_pod}, peer {peer_pod})");

    let describe_end = || {
        format!(
            "unsolicited {:?}; {}\nadapter log:\n{}",
            adapter.unsolicited(),
            describe(),
            adapter.log()
        )
    };
    let end = wait_until(
        "the resumed turn's End reaching the peer's adapter",
        Duration::from_secs(180),
        Duration::from_secs(2),
        || {
            Ok(adapter
                .unsolicited()?
                .into_iter()
                .find(|e| e["turn_id"] == turn_id.as_str()))
        },
        describe_end,
    )?;
    let resumes = turn_field(&conv, "resume_count::text", None)?;
    let close_rows = psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = 'tool' AND m.content::text LIKE '%{MAY_OR_MAY_NOT}%'"
    ))?;
    if resumes == "0" && tool_progress(&conv)?.1 == "1" && close_rows.trim() == "0" {
        bail!("HARNESS_SLOW: the tool call completed before the kill (resume_count 0, the tool row holds a real result); the turn was never resumed");
    }
    assert!(
        end["error"].is_null(),
        "the resumed turn ends normally: {end}"
    );
    assert!(
        end["text"]
            .as_str()
            .unwrap_or_default()
            .contains(MAY_OR_MAY_NOT),
        "the reply carries the dangling call's close text: {end}"
    );
    assert_eq!(
        psql_scalar(&format!("SELECT state || '/' || coalesce(end_reason, '-') || '/' || resume_count FROM turn WHERE id = '{turn_id}'"))?,
        "ended/completed/1",
        "the resumed turn's row: one takeover, completed, under the original id"
    );
    assert_eq!(
        tool_progress(&conv)?.1,
        "1",
        "exactly one tool row (the dangling call's close)"
    );
    wait_until(
        "the stored End acked",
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
    drop(pf);
    Ok(())
}
