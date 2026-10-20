//! Durable channel delivery with acknowledgement (#155, #171; spec
//! docs/specs/2026-10-19-v2-channel-delivery-ack.md section 9), end to end.
//!
//! A schedule fires while the `acks` adapter (reference channel-http) is disconnected, so its End is stored in
//! `channel_outbound`. The coordinator is then restarted, and a fresh adapter attaches: the stored End is redelivered
//! (it has no waiting request, so channel-http puts it in the conversation inbox), acked, and the row deleted.
//!
//! Deviation from "scale channel-http to 0": in this suite channel-http is a LOCAL process (`ChannelHttpProcess`), not a
//! cluster Deployment, so "scaled to 0" is dropping the process and "scaled to 1" is starting a new one on the same
//! instance id. There is therefore no replica count to restore; the guard below deletes the schedule on every exit.
//!
//! The failure path (`Ack.error`, resend backoff, expiry) is not repeated here: `fake-llm`'s `DELAY_MS` holds a turn
//! open but cannot make an adapter fail to render, and the coordinator integration tests (in-process + pg) cover it.
//!
//! Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`, like every suite in this directory.
mod support;

use std::time::Duration;

use anyhow::{Context, Result};
use support::*;

const USER: &str = "delivery-ack-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "delivery-ack-http";
const CONVERSATION: &str = "conv-delivery-ack-1";
/// The schedule fires this long after creation: the adapter must be gone before then.
const FIRE_LEAD_SECS: i64 = 25;

/// Deletes the schedule (and its invoke roles) on every exit, pass or fail.
struct ScheduleGuard(Option<String>);

impl Drop for ScheduleGuard {
    fn drop(&mut self) {
        let Some(id) = &self.0 else { return };
        for sql in [
            format!("DELETE FROM role WHERE name LIKE 'schedule-invoke-{id}-%'"),
            format!("DELETE FROM schedule WHERE id::text = '{id}'"),
            format!("DELETE FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("channel_delivery_ack cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

fn outbound_rows() -> Result<usize> {
    psql_scalar(&format!(
        "SELECT count(*) FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}' AND state = 'pending'"
    ))?
    .parse()
    .context("count(*) was not a number")
}

fn start_adapter(credential_file: &std::path::Path) -> Result<(ChannelHttpProcess, PortForward)> {
    let binary = channel_http_binary()?;
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        CHANNEL,
        credential_file,
    )?;
    Ok((adapter, pf))
}

#[test]
fn a_schedule_end_stored_while_disconnected_survives_a_coordinator_restart_and_is_delivered_once(
) -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    let marker = unique("ackmark");

    let credential = seed_e2e_fixture(CHANNEL, USER, &["kubeclaw/schedule_turn"], &[])?;
    let credential_file = write_temp_credential("delivery-ack", &credential);
    let mut guard = ScheduleGuard(None);
    // Pre-clean: a crashed earlier run must not leave a row that makes the polls below vacuous.
    psql_scalar(&format!(
        "DELETE FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'"
    ))?;

    // 1. Create the conversation and a schedule against it, then take the adapter away ("scale to 0").
    let (adapter, pf) = start_adapter(&credential_file)?;
    let fire_at = chrono::Utc::now() + chrono::Duration::seconds(FIRE_LEAD_SECS);
    let args = serde_json::json!({"payload": marker, "at": fire_at.to_rfc3339()}).to_string();
    let reply = adapter.say(
        NATIVE_USER,
        CONVERSATION,
        &format!("CALL_TOOL:kubeclaw/schedule_turn:{args}"),
        &unique("sched"),
    )?;
    let id = first_json_object(&reply)
        .with_context(|| format!("schedule_turn reply: {reply:?}"))?["schedule_id"]
        .as_str()
        .with_context(|| format!("no schedule_id in {reply}"))?
        .to_string();
    guard.0 = Some(id);
    drop(adapter);
    drop(pf);
    assert_eq!(
        outbound_rows()?,
        0,
        "nothing is stored before the schedule fires"
    );

    // 2. The schedule fires with no adapter attached: its End must land in channel_outbound.
    wait_until(
        "the schedule's End stored in channel_outbound",
        Duration::from_secs(FIRE_LEAD_SECS as u64 + 90),
        Duration::from_secs(2),
        || Ok((outbound_rows()? == 1).then_some(())),
        || format!("pending rows = {:?}", outbound_rows()),
    )?;

    // 3. Restart the coordinator: the stored End must survive it.
    restart_deployment_and_wait_stable("coordinator", "app=coordinator")?;
    assert_eq!(
        outbound_rows()?,
        1,
        "the row survived the coordinator restart"
    );

    // 4. A fresh adapter attaches ("scale to 1"): the End is redelivered, acked, and the row deleted.
    let (adapter, _pf) = start_adapter(&credential_file)?;
    wait_until(
        "the redelivered End acked and its row deleted",
        Duration::from_secs(90),
        Duration::from_secs(2),
        || Ok((outbound_rows()? == 0).then_some(())),
        || {
            format!(
                "pending rows = {:?}\nadapter log:\n{}",
                outbound_rows(),
                adapter.log()
            )
        },
    )?;

    // 5. The End reached the adapter's inbox with the schedule's reply text, exactly once.
    let body: serde_json::Value = reqwest::blocking::Client::new()
        .get(format!(
            "http://{}/v1/conversations/{CONVERSATION}/inbox",
            adapter.http_addr
        ))
        .timeout(Duration::from_secs(10))
        .send()
        .context("GET inbox")?
        .json()
        .context("inbox body was not JSON")?;
    let ends = body["ends"].as_array().context("inbox has no ends array")?;
    let matching: Vec<_> = ends
        .iter()
        .filter(|e| e["text"].as_str().is_some_and(|t| t.contains(&marker)))
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "exactly one End carries the schedule's reply: {body}"
    );
    Ok(())
}
