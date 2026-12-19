// e2e/tests/replica_outbound.rs
//
// Coordinator HA R9 (docs/specs/2026-12-11-v2-coordinator-ha.md): an adapter on a replica that does NOT own a turn receives the turn's
// must-deliver frames. Routing (fix wave A): a turn's frames go to the session its inbound arrived on while that session is alive, else
// to the instance's current session. The replica that admits a message owns its turn, and the session the message arrived on is
// attached to that replica, so a non-owner replica's adapter can only be given frames once the origin session is gone. The arrangement
// makes that true by construction instead of by luck:
//
//   1. adapter A attaches to pod 0 and adapter B to pod 1, both for one channel instance (two `channel_session` rows);
//   2. a slow capability-echo `sleep` turn (10 s) is sent through adapter A: pod 0 admits it and owns it (asserted on the turn row),
//      and the Start is sent on A by pod 0 (asserted on the Start row's `claimed_by`);
//   3. adapter A is killed mid-turn (its session row goes), so the origin is dead and B, on pod 1 (the non-owner), is the only session;
//   4. when the tool ends, the turn's End falls back to B: exactly once, with no error, nothing left pending, the turn `completed`.
//
// The Start going to the origin adapter on the owner replica, and not to B, is part of the ruling and is asserted. The rows live in
// `channel_outbound` in state `sent` once delivered; only `pending` rows count as left over.
//
// The test switches the Deployment to two active replicas itself (`support::replicas::ensure_active_replicas`) and restores single
// mode when it ends, or runs as is on a profile made with `KUBECLAW_E2E_COORDINATOR_REPLICAS=2 ./cluster-up.sh`.
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it. Needs a Ready `deployment/capability-echo` and a
// coordinator image with migration 0118 (a `cluster-refresh.sh` after building the images).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`, like every suite in this directory.
mod support;

use std::time::Duration;

use anyhow::{bail, Context, Result};
use support::replicas::{
    ensure_active_replicas, instance_of_pod, port_forward_to_pod, turn_owner_pod,
};
use support::*;

const USER: &str = "replica-outbound-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const CHANNEL: &str = "replica-outbound-http";
/// echo's longest sleep is 10 s: adapter A must be killed, and its session row gone, inside that hold.
const HOLD: &str = r#"CALL_TOOL:echo__sleep:{"ms":10000}"#;

fn clean() {
    for sql in [
        format!("DELETE FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'"),
        format!("DELETE FROM turn WHERE channel_instance_id = '{CHANNEL}'"),
        format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("replica_outbound cleanup failed ({sql}): {e:#}");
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
        "turns {:?}; pending outbound {:?}; outbound {:?}; sessions {:?}",
        psql_scalar(&format!(
            "SELECT id || ' ' || state || ' ' || coalesce(end_reason, '-') || ' owner=' || owner_instance FROM turn WHERE channel_instance_id = '{CHANNEL}' AND kind <> 'maintenance' ORDER BY queue_seq"
        )),
        pending_outbound(),
        psql_scalar(&format!(
            "SELECT string_agg(kind || ' ' || state || ' by=' || coalesce(claimed_by::text, '-'), '; ' ORDER BY id) FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'"
        )),
        psql_scalar(&format!(
            "SELECT string_agg(instance::text || ' seq=' || attach_seq, '; ' ORDER BY attach_seq) FROM channel_session WHERE channel_instance_id = '{CHANNEL}'"
        ))
    )
}

fn sessions() -> Result<u32> {
    let out = psql_scalar(&format!(
        "SELECT count(*) FROM channel_session WHERE channel_instance_id = '{CHANNEL}'"
    ))?;
    out.trim()
        .parse()
        .with_context(|| format!("session count was `{out}`"))
}

/// The replica (`coordinator_instance.id`) that sent the Start of `turn`, once it was sent.
fn start_sent_by(turn: &str) -> Result<Option<String>> {
    let id = psql_scalar(&format!(
        "SELECT coalesce(claimed_by::text, '') FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}' AND turn_id = '{turn}' AND kind = 'start' AND state = 'sent'"
    ))?;
    Ok((!id.trim().is_empty()).then(|| id.trim().to_string()))
}

/// The id of the one non-maintenance turn of the conversation, once its row is `running`.
fn running_turn(conv: &str) -> Result<Option<String>> {
    let id = psql_scalar(&format!(
        "SELECT id FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' AND kind <> 'maintenance' AND state = 'running' LIMIT 1"
    ))?;
    Ok((!id.trim().is_empty()).then(|| id.trim().to_string()))
}

/// Rows still waiting for delivery or for an ack (delivered rows stay behind in state `sent`).
fn pending_outbound() -> Result<u32> {
    let out = psql_scalar(&format!(
        "SELECT count(*) FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}' AND state = 'pending'"
    ))?;
    out.trim()
        .parse()
        .with_context(|| format!("outbound count was `{out}`"))
}

fn ends_of(adapter: &ChannelHttpProcess, turn: &str) -> Result<Vec<serde_json::Value>> {
    Ok(adapter
        .unsolicited()?
        .into_iter()
        .filter(|e| e["turn_id"] == turn)
        .collect())
}

#[test]
fn an_adapter_on_the_non_owner_replica_gets_the_end_when_the_origin_session_dies() -> Result<()> {
    ensure_control_plane()?;
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    // Declared first, so it is dropped last: single mode is restored after everything else is torn down.
    let replicas = ensure_active_replicas(2)?;
    assert_eq!(replicas.pods.len(), 2, "two coordinator pods expected");
    let _ring = shared_ring();
    let conv = unique("conv-outbound");
    let credential = seed_e2e_fixture_with_capability(
        CHANNEL,
        USER,
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
    )?;
    let credential_file = write_temp_credential("replica-outbound", &credential);
    clean();
    let _clean = CleanOnExit;

    // Both port-forwards and both adapters exist before the timed hold starts: the hold is only 10 s.
    let binary = channel_http_binary()?;
    let pf0 = port_forward_to_pod(&replicas.pods[0], 9000)?;
    let pf1 = port_forward_to_pod(&replicas.pods[1], 9000)?;
    let addr = |pf: &PortForward| format!("http://127.0.0.1:{}", pf.local_port);
    let adapter_a = ChannelHttpProcess::start(&binary, &addr(&pf0), CHANNEL, &credential_file)?;
    let adapter_b = ChannelHttpProcess::start(&binary, &addr(&pf1), CHANNEL, &credential_file)?;
    wait_until(
        "both adapters' sessions",
        Duration::from_secs(60),
        Duration::from_millis(250),
        || Ok((sessions()? == 2).then_some(())),
        describe,
    )?;

    let asked = adapter_a.say_in_background(NATIVE_USER, &conv, HOLD, &unique("k-outbound"));
    let turn = wait_until(
        "the turn being `running`",
        Duration::from_secs(90),
        Duration::from_millis(250),
        || running_turn(&conv),
        describe,
    )?;
    assert_eq!(
        turn_owner_pod(&turn)?.as_deref(),
        Some(replicas.pods[0].as_str()),
        "pod 0 admitted the message, so it must own the turn: {}",
        describe()
    );
    // The Start is the origin session's: it was sent by pod 0 (A's replica), not handed to the newer session on pod 1.
    let pod0_instance =
        instance_of_pod(&replicas.pods[0])?.context("pod 0 has no live instance row")?;
    let start_by = wait_until(
        "the Start being sent",
        Duration::from_secs(60),
        Duration::from_millis(250),
        || start_sent_by(&turn),
        describe,
    )?;
    assert_eq!(
        start_by,
        pod0_instance,
        "the Start goes to the adapter the message arrived on, on the owner's replica: {}",
        describe()
    );
    assert!(
        ends_of(&adapter_b, &turn)?.is_empty(),
        "the non-owner's adapter has no End while the origin session is alive: {}",
        describe()
    );

    // Adapter A is killed mid-turn (its request fails, which is expected): the origin is gone, B on pod 1 is the only session.
    drop(adapter_a);
    let _ = asked.join();
    wait_until(
        "adapter A's session row being gone",
        Duration::from_secs(30),
        Duration::from_millis(250),
        || Ok((sessions()? == 1).then_some(())),
        describe,
    )?;
    let adapter1 = adapter_b;

    wait_until(
        "the End reaching pod 1's adapter",
        Duration::from_secs(60),
        Duration::from_millis(250),
        || Ok((!ends_of(&adapter1, &turn)?.is_empty()).then_some(())),
        describe,
    )?;
    wait_until(
        "the turn `completed` and no outbound row pending",
        Duration::from_secs(30),
        Duration::from_millis(250),
        || {
            let reason = psql_scalar(&format!(
                "SELECT state || ' ' || coalesce(end_reason, '-') FROM turn WHERE id = '{turn}'"
            ))?;
            Ok((reason.trim() == "ended completed" && pending_outbound()? == 0).then_some(()))
        },
        describe,
    )?;
    // Exactly once: give a duplicate redelivery a moment to show itself, then count again.
    std::thread::sleep(Duration::from_secs(3));
    let ends = ends_of(&adapter1, &turn)?;
    assert_eq!(
        ends.len(),
        1,
        "the reply must be rendered exactly once through pod 1's adapter (the non-owner): {ends:?}; {}",
        describe()
    );
    assert!(
        ends[0]["error"].is_null(),
        "the End must carry no error: {ends:?}"
    );
    assert_eq!(pending_outbound()?, 0, "{}", describe());
    Ok(())
}
