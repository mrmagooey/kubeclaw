// e2e/tests/ha_adapters.rs
//
// Coordinator HA R11 (docs/specs/2026-12-11-v2-coordinator-ha.md, section 9 "Full HA e2e suite"): channel adapters and the outbound
// path with THREE active replicas on the HA profile (`e2e/manifests-ha`, `KUBECLAW_E2E_COORDINATOR_REPLICAS=3`, fixture-less
// `kubeclaw-e2e-2`). Each adapter's gRPC session goes to ONE pod (a port-forward to the pod), so the session a frame is routed to and the
// replica that sends it are known.
//
//   * `an_adapter_moved_to_another_replica_mid_turn_gets_the_end_once_in_order`: an adapter on pod 0 starts a held turn and queues a
//     second message of the same conversation, then goes away; a new adapter of the instance attaches to pod 1 while the first turn is
//     still inside its tool. It gets both Ends, once each, turn 1's first; the moved adapter streamed nothing of turn 1 (chunks may be
//     missing) and turn 1's End carries the full text.
//   * `two_sessions_of_one_instance_on_two_replicas_each_get_their_own_replies`: adapters of one instance on pods 0 and 2 run a turn
//     each at the same time; each turn is owned by its entry pod, each reply goes back on its own session (Start sent by the entry
//     pod), neither adapter sees the other's End, and both sessions stay attached.
//
// Races are forced by order (a held tool, a killed adapter), never by sleeps; every wait has a deadline. Coordinator logs are followed
// (`PodLogs`) and printed on failure. Every test ends with the three replicas Ready; the file is retried whole
// (gate/whole-file-retry.txt).
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it on the HA profile with `--test-threads=1`.
mod support;

use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use support::ha::*;
use support::replicas::{ensure_ha_profile, instance_of_pod, wait_ha_ready, PodLogs};
use support::*;

const USER: &str = "ha-adapters-user";
const BUDGET: Duration = Duration::from_secs(120);

/// Cleans the channels at start and on drop, then waits for the three replicas.
struct CleanOnExit {
    channels: Vec<String>,
}

impl CleanOnExit {
    fn new(channels: &[&str]) -> CleanOnExit {
        let g = CleanOnExit {
            channels: channels.iter().map(|c| c.to_string()).collect(),
        };
        g.sweep();
        g
    }

    fn sweep(&self) {
        let refs: Vec<&str> = self.channels.iter().map(String::as_str).collect();
        clean_channels(&refs, &[USER]);
    }
}

impl Drop for CleanOnExit {
    fn drop(&mut self) {
        self.sweep();
        if let Err(e) = wait_ha_ready() {
            eprintln!("ha_adapters cleanup: the three replicas did not come back: {e:#}");
        }
    }
}

fn start() -> Result<Vec<String>> {
    ensure_control_plane()?;
    let pods = ensure_ha_profile()?;
    ensure!(pods.len() == 3, "three coordinator pods expected: {pods:?}");
    let _ring = shared_ring();
    Ok(pods)
}

fn live_instance(pod: &str) -> Result<String> {
    instance_of_pod(pod)?.with_context(|| format!("no live coordinator_instance row for {pod}"))
}

/// A call of the hold tool for `seconds` whose result echoes `marker`.
fn hold_with(tool: &str, seconds: u64, marker: &str) -> String {
    format!(r#"CALL_TOOL:{tool}:{{"seconds":{seconds},"echo":"{marker}"}}"#)
}

/// Waits until the conversation's first turn runs inside a call of `tool` (its Job exists).
fn wait_inside(channel: &str, conv: &str, tool: &str) -> Result<TurnRow> {
    wait_until(
        &format!("{channel}/{conv} running inside {tool}"),
        BUDGET,
        Duration::from_millis(500),
        || {
            let Some(t) = turns_in(channel, conv)?.into_iter().next() else {
                return Ok(None);
            };
            Ok((t.state == "running" && !live_tool_jobs(tool, &t.id)?.is_empty()).then_some(t))
        },
        || describe_turns(&[channel]),
    )
}

/// Waits until every turn row of the conversation has ended (at least `n` rows).
fn wait_all_ended(channel: &str, conv: &str, n: usize) -> Result<Vec<TurnRow>> {
    wait_until(
        &format!("the {n} turns of {channel}/{conv} ended"),
        Duration::from_secs(180),
        Duration::from_secs(1),
        || {
            let rows = turns_in(channel, conv)?;
            Ok((rows.len() >= n && rows.iter().all(|t| t.state == "ended")).then_some(rows))
        },
        || describe_turns(&[channel]),
    )
}

/// The replica (`coordinator_instance.id`) that sent the Start of `turn`, once it was sent.
fn start_sent_by(channel: &str, turn: &str) -> Result<Option<String>> {
    let id = psql_scalar(&format!(
        "SELECT coalesce(claimed_by::text, '') FROM channel_outbound WHERE channel_instance_id = '{channel}' AND turn_id = '{turn}' \
         AND kind = 'start' AND state = 'sent'"
    ))?;
    Ok((!id.trim().is_empty()).then(|| id.trim().to_string()))
}

fn wait_outbox_settled(channel: &str) -> Result<()> {
    wait_until(
        &format!("the outbox of {channel} settled"),
        Duration::from_secs(90),
        Duration::from_secs(1),
        || Ok((unsettled_outbox(&[channel])? == 0).then_some(())),
        || {
            format!(
                "{:?}",
                psql_scalar(&format!(
                    "SELECT string_agg(kind || ' ' || state, '; ' ORDER BY id) FROM channel_outbound WHERE channel_instance_id = '{channel}'"
                ))
            )
        },
    )
}

#[test]
fn an_adapter_moved_to_another_replica_mid_turn_gets_the_end_once_in_order() -> Result<()> {
    const CHANNEL: &str = "ha-adapters-move";
    const TOOL: &str = "hamove";
    let pods = start()?;
    let logs = PodLogs::start("ha-adapters-move");
    let _clean = CleanOnExit::new(&[CHANNEL]);
    let r = (|| -> Result<()> {
        let ch = seed_channel(CHANNEL, USER, TOOL, &[])?;
        let (i0, i1) = (live_instance(&pods[0])?, live_instance(&pods[1])?);
        let first = adapter_on(&pods[0], &ch)?;
        wait_sessions(CHANNEL, &[&i0])?;
        let conv = unique("ha-move");
        let s1 = first.adapter.say_in_background(
            NATIVE_USER,
            &conv,
            &hold_with(TOOL, 45, "moved-turn-one"),
            &unique("k1"),
        );
        let t1 = wait_inside(CHANNEL, &conv, TOOL)?;
        ensure!(
            t1.owner == i0,
            "turn 1 entering through pod 0 is owned there: {}",
            describe_turns(&[CHANNEL])
        );
        let s2 = first
            .adapter
            .say_in_background(NATIVE_USER, &conv, "moved second", &unique("k2"));
        let t2 = wait_until(
            "turn 2 queued behind turn 1",
            BUDGET,
            Duration::from_millis(250),
            || {
                Ok(turns_in(CHANNEL, &conv)?
                    .into_iter()
                    .find(|t| t.id != t1.id && t.state == "queued"))
            },
            || describe_turns(&[CHANNEL]),
        )?;

        // The adapter moves: its process goes (its session row with it), and a new one attaches to pod 1.
        drop(first);
        let _ = s1.join();
        let _ = s2.join();
        wait_sessions::<&str>(CHANNEL, &[])?;
        let moved = adapter_on(&pods[1], &ch)?;
        wait_sessions(CHANNEL, &[&i1])?;
        let now = turns_in(CHANNEL, &conv)?;
        if !now.iter().any(|t| t.id == t1.id && t.state == "running")
            || live_tool_jobs(TOOL, &t1.id)?.is_empty()
        {
            bail!(
                "HARNESS_SLOW: turn 1 left its tool before the adapter moved: {}",
                describe_turns(&[CHANNEL])
            );
        }

        let rows = wait_all_ended(CHANNEL, &conv, 2)?;
        for t in &rows {
            ensure!(
                t.end_reason == "completed" && t.resume_count == 0 && t.owner == i0,
                "both turns completed on pod 0, never resumed (the adapter moved, not the owner): {}",
                describe_turns(&[CHANNEL])
            );
        }
        wait_until(
            "both Ends at the moved adapter",
            BUDGET,
            Duration::from_secs(1),
            || {
                Ok((!ends_for(&moved.adapter, &t1.id)?.is_empty()
                    && !ends_for(&moved.adapter, &t2.id)?.is_empty())
                .then_some(()))
            },
            || {
                format!(
                    "{:?}; adapter log:\n{}",
                    moved.adapter.unsolicited(),
                    moved.adapter.log()
                )
            },
        )?;
        wait_outbox_settled(CHANNEL)?;

        let seen = moved.adapter.unsolicited()?;
        let order: Vec<&str> = seen
            .iter()
            .filter_map(|e| {
                if e["turn_id"] == t1.id.as_str() {
                    Some("end-1")
                } else if e["turn_id"] == t2.id.as_str() {
                    Some("end-2")
                } else {
                    None
                }
            })
            .collect();
        ensure!(
            order == ["end-1", "end-2"],
            "each End once, in turn order, at the moved adapter: {order:?}"
        );
        let end1 = &ends_for(&moved.adapter, &t1.id)?[0];
        let text1 = end1["text"].as_str().unwrap_or_default();
        ensure!(
            end1["error"].is_null() && text1.starts_with("tool result received:") && text1.contains("moved-turn-one"),
            "turn 1's End carries the full reply (nothing of it was streamed to this adapter): {end1}"
        );
        let end2 = &ends_for(&moved.adapter, &t2.id)?[0];
        ensure!(
            end2["error"].is_null() && end2["text"] == "echo: moved second",
            "turn 2's End: {end2}"
        );
        Ok(())
    })();
    if r.is_err() {
        logs.failed();
    }
    r
}

#[test]
fn two_sessions_of_one_instance_on_two_replicas_each_get_their_own_replies() -> Result<()> {
    const CHANNEL: &str = "ha-adapters-two";
    const TOOL: &str = "hatwo";
    let pods = start()?;
    let logs = PodLogs::start("ha-adapters-two");
    let _clean = CleanOnExit::new(&[CHANNEL]);
    let r = (|| -> Result<()> {
        let ch = seed_channel(CHANNEL, USER, TOOL, &[])?;
        let (i0, i2) = (live_instance(&pods[0])?, live_instance(&pods[2])?);
        let a = adapter_on(&pods[0], &ch)?;
        wait_sessions(CHANNEL, &[&i0])?;
        let b = adapter_on(&pods[2], &ch)?;
        wait_sessions(CHANNEL, &[&i0, &i2])?;

        let (conv_a, conv_b) = (unique("ha-two-a"), unique("ha-two-b"));
        let sa = a.adapter.say_in_background(
            NATIVE_USER,
            &conv_a,
            &hold_with(TOOL, 30, "session-a"),
            &unique("ka"),
        );
        let sb = b.adapter.say_in_background(
            NATIVE_USER,
            &conv_b,
            &hold_with(TOOL, 30, "session-b"),
            &unique("kb"),
        );
        let ta = wait_inside(CHANNEL, &conv_a, TOOL)?;
        let tb = wait_inside(CHANNEL, &conv_b, TOOL)?;
        // Both run at once: the first must still be inside its tool now that the second is.
        if live_tool_jobs(TOOL, &ta.id)?.is_empty() {
            bail!(
                "HARNESS_SLOW: turn a left its tool before turn b entered its own: {}",
                describe_turns(&[CHANNEL])
            );
        }
        ensure!(
            ta.owner == i0 && tb.owner == i2,
            "each turn is owned by its entry pod: {}",
            describe_turns(&[CHANNEL])
        );

        let out_a = sa
            .join()
            .map_err(|_| anyhow!("turn a's thread panicked"))??;
        let out_b = sb
            .join()
            .map_err(|_| anyhow!("turn b's thread panicked"))??;
        ensure!(
            out_a.contains("session-a") && !out_a.contains("session-b"),
            "adapter a's own reply: {out_a:?}"
        );
        ensure!(
            out_b.contains("session-b") && !out_b.contains("session-a"),
            "adapter b's own reply: {out_b:?}"
        );
        for (conv, id) in [(&conv_a, &ta.id), (&conv_b, &tb.id)] {
            let rows = wait_all_ended(CHANNEL, conv, 1)?;
            ensure!(
                rows.len() == 1 && rows[0].id == *id && rows[0].end_reason == "completed",
                "{}",
                describe_turns(&[CHANNEL])
            );
        }
        // Each Start was sent by the entry pod, on the session the message arrived on.
        ensure!(
            start_sent_by(CHANNEL, &ta.id)?.as_deref() == Some(i0.as_str())
                && start_sent_by(CHANNEL, &tb.id)?.as_deref() == Some(i2.as_str()),
            "Starts sent by {i0} (a) and {i2} (b): {:?} {:?}",
            start_sent_by(CHANNEL, &ta.id),
            start_sent_by(CHANNEL, &tb.id)
        );
        wait_outbox_settled(CHANNEL)?;
        ensure!(
            ends_for(&a.adapter, &tb.id)?.is_empty() && ends_for(&b.adapter, &ta.id)?.is_empty(),
            "neither adapter gets the other's End: a {:?}, b {:?}",
            a.adapter.unsolicited(),
            b.adapter.unsolicited()
        );
        ensure!(
            ends_for(&a.adapter, &ta.id)?.is_empty() && ends_for(&b.adapter, &tb.id)?.is_empty(),
            "each End answered its waiting request (none was unsolicited)"
        );
        // The older session stays attached (no supersede close).
        ensure!(
            session_instances(CHANNEL)? == [i0.clone(), i2.clone()],
            "both sessions still attached: {:?}",
            session_instances(CHANNEL)
        );
        Ok(())
    })();
    if r.is_err() {
        logs.failed();
    }
    r
}
