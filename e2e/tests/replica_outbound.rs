// e2e/tests/replica_outbound.rs
//
// Coordinator HA R9 (docs/specs/2026-12-11-v2-coordinator-ha.md): an adapter attached to a replica that does NOT own a turn still
// receives that turn's reply. A slow capability-echo `sleep` turn is started through pod 0's adapter (so pod 0 owns it); pod 0's
// adapter is then stopped and replaced by an adapter for the same channel instance on pod 1 before the tool ends. The End of the
// turn must reach pod 1's adapter exactly once, nothing stays pending in `channel_outbound`, and the turn ends `completed`.
//
// The test switches the Deployment to two active replicas itself (`support::replicas::ensure_active_replicas`) and restores single
// mode when it ends, or runs as is on a profile made with `KUBECLAW_E2E_COORDINATOR_REPLICAS=2 ./cluster-up.sh`.
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it. Needs a Ready `deployment/capability-echo` and a
// coordinator image with migration 0117 (a `cluster-refresh.sh` after building the images).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`, like every suite in this directory.
mod support;

use std::time::Duration;

use anyhow::{bail, Context, Result};
use support::replicas::{ensure_active_replicas, port_forward_to_pod, turn_owner_pod};
use support::*;

const USER: &str = "replica-outbound-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const CHANNEL: &str = "replica-outbound-http";
/// echo's longest sleep is 10 s: the adapter swap must finish inside that hold.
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
        "turns {:?}; outbound {:?}",
        psql_scalar(&format!(
            "SELECT id || ' ' || state || ' ' || coalesce(end_reason, '-') || ' owner=' || owner_instance FROM turn WHERE channel_instance_id = '{CHANNEL}' AND kind <> 'maintenance' ORDER BY queue_seq"
        )),
        pending_outbound()
    )
}

/// The id of the one non-maintenance turn of the conversation, once its row is `running`.
fn running_turn(conv: &str) -> Result<Option<String>> {
    let id = psql_scalar(&format!(
        "SELECT id FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' AND kind <> 'maintenance' AND state = 'running' LIMIT 1"
    ))?;
    Ok((!id.trim().is_empty()).then(|| id.trim().to_string()))
}

fn pending_outbound() -> Result<u32> {
    let out = psql_scalar(&format!(
        "SELECT count(*) FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'"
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
fn an_adapter_on_the_non_owner_replica_gets_start_and_end() -> Result<()> {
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

    // Both port-forwards exist before the timed hold starts: the hold is only 10 s.
    let binary = channel_http_binary()?;
    let pf0 = port_forward_to_pod(&replicas.pods[0], 9000)?;
    let pf1 = port_forward_to_pod(&replicas.pods[1], 9000)?;
    let addr = |pf: &PortForward| format!("http://127.0.0.1:{}", pf.local_port);
    let adapter0 = ChannelHttpProcess::start(&binary, &addr(&pf0), CHANNEL, &credential_file)?;

    let asked = adapter0.say_in_background(NATIVE_USER, &conv, HOLD, &unique("k-outbound"));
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

    // Swap adapters: pod 0's goes away (its request fails, which is expected), pod 1's attaches for the same instance.
    drop(adapter0);
    let _ = asked.join();
    let adapter1 = ChannelHttpProcess::start(&binary, &addr(&pf1), CHANNEL, &credential_file)?;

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
        "the reply must be rendered exactly once through pod 1's adapter: {ends:?}; {}",
        describe()
    );
    assert!(
        ends[0]["error"].is_null(),
        "the End must carry no error: {ends:?}"
    );
    assert_eq!(pending_outbound()?, 0, "{}", describe());
    Ok(())
}
