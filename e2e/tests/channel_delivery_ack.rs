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
//! The failure path is the second test: a message carrying `DELAY_MS:<n>` keeps the turn open in `fake-llm`; the client
//! drops its HTTP request meanwhile, so channel-http finds the End's bound request gone and sends
//! `Ack{error: recipient_gone}`. Resend backoff and expiry are covered by the coordinator integration tests (in-process + pg).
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

/// Deletes this test's schedules (scoped by its own channel instance and conversation, so a failure before the
/// schedule id is parsed cannot leak them) with their invoke roles, and its outbound rows, on every exit.
struct ScheduleGuard(&'static str, &'static str);

impl Drop for ScheduleGuard {
    fn drop(&mut self) {
        let (channel, conversation) = (self.0, self.1);
        let scope = format!(
            "SELECT id FROM schedule WHERE channel_instance_id = '{channel}' AND conversation_ref = '{conversation}'"
        );
        for sql in [
            format!(
                "DELETE FROM role WHERE EXISTS (SELECT 1 FROM ({scope}) m WHERE role.name LIKE 'schedule-invoke-' || m.id::text || '-%')"
            ),
            format!("DELETE FROM schedule WHERE channel_instance_id = '{channel}' AND conversation_ref = '{conversation}'"),
            format!("DELETE FROM channel_outbound WHERE channel_instance_id = '{channel}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("channel_delivery_ack cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

/// True on the active-mode (HA) profiles, where an acked End is kept as a tombstone instead of deleted.
fn active_mode() -> Result<bool> {
    Ok(overlay_mode_of(profile_overlay_dir()?) == "active")
}

/// SQL for an acked End tombstone (`channel_outbound::ack_keep`): state `sent`, frame nulled, and `done_at` set by the ack's own
/// statement AFTER the send recorded `sent_at` (`mark_sent`). A `claim` also sets state `sent` and nulls the frame, but with
/// `done_at = sent_at` in the same statement, so a delivered-but-never-acked End does not match.
const ACKED_END: &str =
    "kind = 'end' AND state = 'sent' AND end_frame IS NULL AND done_at > sent_at";
/// A Start row claimed `sent` when it goes out (`claim`): never acked, so `sent` is its done state.
const SENT_START: &str = "kind = 'start' AND state = 'sent'";

/// Rows of this instance that are not DONE: `pending_only` counts the undelivered Ends. Otherwise every row that is not done, so a
/// failed or expired row cannot satisfy the "acked" polls. Single mode: done is "deleted", so every row counts (exactly the old
/// check). Active mode: done is an acked End tombstone ([`ACKED_END`]) or a sent Start ([`SENT_START`]); a delivered End whose ack
/// never came stays counted.
fn outbound_rows(pending_only: bool) -> Result<usize> {
    let filter = if pending_only {
        // Active mode also holds pending Start rows; the stored End is the pending `end`. Single mode: the old check, every pending row.
        if active_mode()? {
            " AND state = 'pending' AND kind = 'end'"
        } else {
            " AND state = 'pending'"
        }
        .to_string()
    } else if active_mode()? {
        format!(" AND NOT ({ACKED_END}) AND NOT ({SENT_START})")
    } else {
        String::new()
    };
    psql_scalar(&format!(
        "SELECT count(*) FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}'{filter}"
    ))?
    .parse()
    .context("count(*) was not a number")
}

/// Active mode: how many acked End tombstones this instance holds.
fn acked_end_rows() -> Result<usize> {
    psql_scalar(&format!(
        "SELECT count(*) FROM channel_outbound WHERE channel_instance_id = '{CHANNEL}' AND {ACKED_END}"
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
    let _guard = ScheduleGuard(CHANNEL, CONVERSATION);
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
    eprintln!("created schedule {id}");
    drop(adapter);
    drop(pf);
    // The schedule-creation turn's own End is acked asynchronously: wait for its row to go.
    wait_until(
        "the creation turn's End row deleted",
        Duration::from_secs(FIRE_LEAD_SECS as u64),
        Duration::from_secs(1),
        || Ok((outbound_rows(false)? == 0).then_some(())),
        || format!("rows = {:?}", outbound_rows(false)),
    )?;

    // 2. The schedule fires with no adapter attached: its End must land in channel_outbound.
    wait_until(
        "the schedule's End stored in channel_outbound",
        Duration::from_secs(FIRE_LEAD_SECS as u64 + 90),
        Duration::from_secs(2),
        || Ok((outbound_rows(true)? == 1).then_some(())),
        || format!("pending rows = {:?}", outbound_rows(true)),
    )?;

    let acked_before = if active_mode()? { acked_end_rows()? } else { 0 };

    // 3. Restart the coordinator: the stored End must survive it.
    restart_deployment_and_wait_stable("coordinator", "app=coordinator")?;
    assert_eq!(
        outbound_rows(true)?,
        1,
        "the row survived the coordinator restart"
    );

    // 4. A fresh adapter attaches ("scale to 1"): the End is redelivered, acked, and the row deleted.
    let (adapter, _pf) = start_adapter(&credential_file)?;
    wait_until(
        "the redelivered End acked and its row deleted",
        Duration::from_secs(90),
        Duration::from_secs(2),
        || Ok((outbound_rows(false)? == 0).then_some(())),
        || {
            format!(
                "rows = {:?}\nadapter log:\n{}",
                outbound_rows(false),
                adapter.log()
            )
        },
    )?;

    if active_mode()? {
        // The scheduled End was acked (a tombstone with done_at after sent_at), not merely claimed.
        assert!(
            acked_end_rows()? > acked_before,
            "the schedule's End left an acked tombstone: before {acked_before}, now {:?}",
            acked_end_rows()
        );
    }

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

const GONE_USER: &str = "delivery-ack-gone-user";
const GONE_CHANNEL: &str = "delivery-ack-gone-http";
const GONE_CONVERSATION: &str = "conv-delivery-ack-gone";

#[test]
fn a_reply_whose_request_was_dropped_is_failed_recipient_gone_and_audited_once() -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    let marker = unique("gonemark");
    let credential = seed_e2e_fixture(GONE_CHANNEL, GONE_USER, &[], &[])?;
    let credential_file = write_temp_credential("delivery-ack-gone", &credential);
    let _guard = ScheduleGuard(GONE_CHANNEL, GONE_CONVERSATION);
    psql_scalar(&format!(
        "DELETE FROM channel_outbound WHERE channel_instance_id = '{GONE_CHANNEL}'"
    ))?;

    let binary = channel_http_binary()?;
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        GONE_CHANNEL,
        &credential_file,
    )?;

    // fake-llm holds the reply for 8 s (the directive is read from the last user message); the client gives up after 2 s.
    let sent = reqwest::blocking::Client::new()
        .post(format!("http://{}/message", adapter.http_addr))
        .json(&serde_json::json!({
            "user": NATIVE_USER,
            "conversation": GONE_CONVERSATION,
            "text": format!("DELAY_MS:8000 {marker}"),
            "idempotency_key": unique("gone"),
        }))
        .timeout(Duration::from_secs(2))
        .send();
    // The SSE head may arrive before the timeout; reading the body then times out instead. Either
    // way the connection is closed here, mid-turn, which drops the adapter's render channel.
    if let Ok(response) = sent {
        let _ = response.text();
    }

    let turn = wait_until(
        "the End's row failed with recipient_gone",
        Duration::from_secs(60),
        Duration::from_secs(2),
        || {
            let row = psql_scalar(&format!(
                "SELECT turn_id FROM channel_outbound WHERE channel_instance_id = '{GONE_CHANNEL}' \
                 AND state = 'failed' AND failure_code = 'recipient_gone'"
            ))?;
            Ok((!row.is_empty()).then_some(row))
        },
        || {
            format!(
                "rows = {:?}\nadapter log:\n{}",
                psql_scalar(&format!(
                    "SELECT state || '/' || coalesce(failure_code, '') FROM channel_outbound WHERE channel_instance_id = '{GONE_CHANNEL}'"
                )),
                adapter.log()
            )
        },
    )?;
    assert!(
        !turn.contains('\n'),
        "exactly one failed row expected, got {turn:?}"
    );
    let audits = psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE reason LIKE 'channel_delivery_failed%' \
         AND reason LIKE '%turn={turn} %' AND reason LIKE '%code=recipient_gone%'"
    ))?;
    assert_eq!(audits, "1", "exactly one audit row for the failed turn");
    Ok(())
}
