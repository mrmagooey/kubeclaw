// e2e/tests/ha_failover.rs
//
// Coordinator HA R11 (docs/specs/2026-12-11-v2-coordinator-ha.md, section 9 "Full HA e2e suite"): failover with THREE active replicas
// on the HA profile (`e2e/manifests-ha`, `KUBECLAW_E2E_COORDINATOR_REPLICAS=3`, fixture-less `kubeclaw-e2e-2`). Process tests run every
// replica on 127.0.0.1; here each replica has its own pod IP, so dead-owner recovery, fencing and the Postgres-loss exit run over real
// addresses.
//
//   * `a_replica_killed_mid_turn_has_its_turn_resumed_once_by_a_peer`: the owner's container is SIGKILLed while its turn is inside a
//     tool call; another instance (normally a peer pod; the killed pod's own restarted container is a new process and may win the claim
//     too, which the test prints) takes the row before the lease lapses, closes the dangling call and completes the turn under its
//     original id (resume_count 1, one tool Job, the End once at an adapter on a surviving pod).
//   * `a_paused_replica_that_thaws_after_takeover_is_fenced_and_the_tool_runs_once`: the owner is frozen (`docker pause`) while the
//     model call is held by the fake LLM (`DELAY_MS`); a peer takes the turn, runs its tool and completes it; the owner is thawed only
//     after the turn ended AND its lease lapsed; its held model answer would run the tool, but the turn is fenced: one tool Job, and
//     `kubeclaw_turns_total{outcome="fenced"}` rises by one on the thawed pod (or, when the thawed process exits 70 before the scrape,
//     its own followed log holds the `turn fenced` line). The pause outlasts the base liveness budget (about 30 s), so the test first
//     rolls the template to a liveness failureThreshold of 30 and restores the original probe on drop.
//   * `a_postgres_restart_makes_every_replica_exit_70_and_running_turns_resume_once`: one running turn per replica; Postgres is
//     SIGKILLed in place (data kept); every coordinator container exits 70 (read from each process's own followed log, not from
//     `lastState`, which a second start that meets Postgres still down overwrites) and restarts; each running turn spends exactly one
//     resume.
//
// Races are forced by order (kill, pause/unpause, a held model answer), never by sleeps; every wait has a deadline. Coordinator logs
// are followed during the run (`PodLogs`) and printed on failure, because the pods that matter are restarted under the test.
// Every test ends with the three replicas Ready again; the file is retried whole (gate/whole-file-retry.txt).
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it on the HA profile with `--test-threads=1`.
mod support;

use std::time::Duration;

use anyhow::{bail, ensure, Result};
use support::ha::*;
use support::replicas::{
    coordinator_container_state, ensure_ha_profile, kill_container, metric_sum, pause_container,
    pod_container_id, relax_liveness, restart_postgres, scrape_metrics, turn_owner_pod,
    unpause_container, wait_ha_ready, PodLogs,
};
use support::*;

const USER: &str = "ha-failover-user";
const MAY_OR_MAY_NOT: &str = "may or may not have completed";
/// The ERROR line `singleton::run_loop` logs right before the loss action exits the process with code 70.
const LOCK_LOST_LINE: &str = "the lock session is lost; marking shutdown and exiting";

/// Cleans the channels at start and on drop, then waits for the three replicas (a failed test must not leave the next one short).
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
            eprintln!("ha_failover cleanup: the three replicas did not come back: {e:#}");
        }
    }
}

/// Thaws a paused container on drop unless `thaw` already did: a frozen coordinator must never outlive the test.
struct Paused {
    container: Option<String>,
}

impl Paused {
    fn thaw(&mut self) -> Result<()> {
        match self.container.take() {
            Some(id) => unpause_container(&id),
            None => Ok(()),
        }
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        if let Err(e) = self.thaw() {
            eprintln!("ha_failover cleanup: unpausing the coordinator container failed: {e:#}");
        }
    }
}

fn start() -> Result<Vec<String>> {
    ensure_control_plane()?;
    let pods = ensure_ha_profile()?;
    let _ring = shared_ring();
    Ok(pods)
}

/// The one turn row of a conversation once it exists.
fn the_turn(channel: &str, conv: &str) -> Result<Option<TurnRow>> {
    Ok(turns_in(channel, conv)?.into_iter().next())
}

/// Waits until the conversation's turn runs and is inside its tool call (tool_use stored, no tool row); bails when the tool
/// already returned (the hold was too short for this cluster).
fn wait_inside_tool(channel: &str, conv: &str) -> Result<TurnRow> {
    wait_until(
        &format!("{channel}/{conv} running inside its tool call"),
        Duration::from_secs(120),
        Duration::from_millis(500),
        || {
            let Some(t) = the_turn(channel, conv)? else {
                return Ok(None);
            };
            let (uses, results) = tool_progress(conv)?;
            if results != 0 {
                bail!("HARNESS_SLOW: the held tool call of {conv} already returned ({uses} tool_use rows, {results} tool rows)");
            }
            Ok((t.state == "running" && uses == 1).then_some(t))
        },
        || describe_turns(&[channel]),
    )
}

/// Waits (through restarts) until the turn row has ended.
fn wait_ended(channel: &str, conv: &str, budget: Duration) -> Result<TurnRow> {
    wait_through(
        &format!("{channel}/{conv} ended"),
        budget,
        Duration::from_secs(1),
        || Ok(the_turn(channel, conv)?.filter(|t| t.state == "ended")),
        || describe_turns(&[channel]),
    )
}

/// Waits for the stored End of `turn_id` at `adapter`, then for the channel's outbox to settle (acked), and returns the Ends seen.
fn wait_end_once(
    adapter: &ChannelHttpProcess,
    channel: &str,
    turn_id: &str,
) -> Result<serde_json::Value> {
    let end = wait_through(
        &format!("the End of {turn_id} at the adapter"),
        Duration::from_secs(180),
        Duration::from_secs(2),
        || Ok(ends_for(adapter, turn_id)?.into_iter().next()),
        || {
            format!(
                "{}\nadapter log:\n{}",
                describe_turns(&[channel]),
                adapter.log()
            )
        },
    )?;
    wait_through(
        &format!("the outbox of {channel} settled"),
        Duration::from_secs(90),
        Duration::from_secs(2),
        || Ok((unsettled_outbox(&[channel])? == 0).then_some(())),
        || {
            format!("{:?}", psql_scalar(&format!("SELECT kind || ' ' || state FROM channel_outbound WHERE channel_instance_id = '{channel}'")))
        },
    )?;
    let n = ends_for(adapter, turn_id)?.len();
    ensure!(n == 1, "the End of {turn_id} reached the adapter {n} times");
    Ok(end)
}

#[test]
fn a_replica_killed_mid_turn_has_its_turn_resumed_once_by_a_peer() -> Result<()> {
    const CHANNEL: &str = "ha-failover-kill";
    const TOOL: &str = "hakill";
    let pods = start()?;
    let logs = PodLogs::start("ha-failover-kill");
    let _clean = CleanOnExit::new(&[CHANNEL]);
    let r = (|| -> Result<()> {
        let ch = seed_channel(CHANNEL, USER, TOOL, &[])?;
        let (owner_pod, peer_pod) = (pods[0].clone(), pods[1].clone());
        let entry = adapter_on(&owner_pod, &ch)?;
        let conv = unique("ha-kill");
        let sent =
            entry
                .adapter
                .say_in_background(NATIVE_USER, &conv, &hold(TOOL, 45), &unique("k"));
        let turn = wait_inside_tool(CHANNEL, &conv)?;
        ensure!(
            turn_owner_pod(&turn.id)?.as_deref() == Some(owner_pod.as_str()),
            "the turn entering through {owner_pod} must be owned there: {}",
            describe_turns(&[CHANNEL])
        );
        let lease = psql_scalar(&format!(
            "SELECT lease_until::text FROM turn WHERE id = '{}'",
            turn.id
        ))?;
        eprintln!(
            "turn {} is inside its tool call on {owner_pod} (instance {}); killing the container",
            turn.id, turn.owner
        );
        kill_container(&pod_container_id(&owner_pod)?)?;
        drop(entry);
        let _ = sent.join();

        // The End goes to the current session of the instance: an adapter on a surviving pod.
        let receiver = adapter_on(&peer_pod, &ch)?;
        let taken = wait_through(
            "the turn taken by another instance",
            Duration::from_secs(120),
            Duration::from_secs(1),
            || Ok(the_turn(CHANNEL, &conv)?.filter(|t| t.owner != turn.owner)),
            || describe_turns(&[CHANNEL]),
        )?;
        assert_eq!(
            psql_scalar(&format!("SELECT now() < '{lease}'::timestamptz"))?.trim(),
            "t",
            "taken before the dead owner's lease ({lease}) lapsed"
        );
        let taker_pod = pod_of_instance(&taken.owner)?;
        let whose = if taker_pod == owner_pod {
            "the killed pod's restarted container"
        } else {
            "a peer pod"
        };
        eprintln!(
            "turn {} taken by instance {} on {taker_pod} ({whose})",
            turn.id, taken.owner
        );

        let end = wait_end_once(&receiver.adapter, CHANNEL, &turn.id)?;
        assert!(
            end["error"].is_null(),
            "the resumed turn ends normally: {end}"
        );
        assert!(
            end["text"]
                .as_str()
                .unwrap_or_default()
                .contains(MAY_OR_MAY_NOT),
            "the dangling call is closed, not re-run: {end}"
        );
        let ended = wait_ended(CHANNEL, &conv, Duration::from_secs(30))?;
        assert_eq!(
            (ended.end_reason.as_str(), ended.resume_count),
            ("completed", 1),
            "one resume, completed: {}",
            describe_turns(&[CHANNEL])
        );
        assert_eq!(ended.id, turn.id, "resumed under its original id");
        assert_eq!(
            tool_progress(&conv)?.1,
            1,
            "one tool row (the close of the dangling call)"
        );
        let jobs = tool_jobs_of_turn(TOOL, &turn.id)?;
        assert_eq!(
            jobs.len(),
            1,
            "the tool ran once (the resume closes the call, it does not run it again): {jobs:?}"
        );
        let (restarts, code) = coordinator_container_state(&owner_pod)?;
        eprintln!("killed pod {owner_pod}: restart count {restarts}, last exit {code:?}");
        Ok(())
    })();
    if r.is_err() {
        logs.failed();
    }
    r
}

#[test]
fn a_paused_replica_that_thaws_after_takeover_is_fenced_and_the_tool_runs_once() -> Result<()> {
    const CHANNEL: &str = "ha-failover-pause";
    const TOOL: &str = "hapause";
    start()?;
    // The pause lasts well over a minute (the frozen owner's lease must lapse and the peer's resumed model call is held too); the base
    // liveness probe (10 s period, default threshold 3) would restart the frozen container after about 30 s. 30 failures = 300 s.
    let liveness = relax_liveness(30)?;
    let pods = liveness.pods.clone();
    let logs = PodLogs::start("ha-failover-pause");
    let _clean = CleanOnExit::new(&[CHANNEL]);
    let r = (|| -> Result<()> {
        let ch = seed_channel(CHANNEL, USER, TOOL, &[])?;
        let (frozen_pod, peer_pod) = (pods[0].clone(), pods[1].clone());
        let fenced = |pod: &str| -> Result<f64> {
            Ok(metric_sum(
                &scrape_metrics(pod)?,
                "kubeclaw_turns_total",
                &[("outcome", "fenced")],
            ))
        };
        let fenced_before = fenced(&frozen_pod)?;
        let (restarts_before, _) = coordinator_container_state(&frozen_pod)?;
        let entry = adapter_on(&frozen_pod, &ch)?;
        let conv = unique("ha-pause");
        // The model's first answer (a tool call) is held 30 s by the fake LLM: the turn sits in that model call when it is frozen. The
        // directive is in an extra argument the tool ignores, so the follow-up call (its last user message is the tool result) is not held.
        let text = format!(
            r#"CALL_TOOL:{TOOL}:{{"seconds":2,"echo":"ha-pause","note":"DELAY_MS:30000"}}"#
        );
        let sent = entry
            .adapter
            .say_in_background(NATIVE_USER, &conv, &text, &unique("k"));
        let turn = wait_until(
            "the turn running on the frozen-to-be pod, still in its model call",
            Duration::from_secs(60),
            Duration::from_millis(300),
            || Ok(the_turn(CHANNEL, &conv)?.filter(|t| t.state == "running")),
            || describe_turns(&[CHANNEL]),
        )?;
        ensure!(
            turn_owner_pod(&turn.id)?.as_deref() == Some(frozen_pod.as_str()),
            "owned by the entry pod: {}",
            describe_turns(&[CHANNEL])
        );
        let lease = psql_scalar(&format!(
            "SELECT lease_until::text FROM turn WHERE id = '{}'",
            turn.id
        ))?;
        let container = pod_container_id(&frozen_pod)?;
        if tool_progress(&conv)? != (0, 0) {
            bail!(
                "HARNESS_SLOW: the held model call answered before the pause: {}",
                describe_turns(&[CHANNEL])
            );
        }
        let mut paused = Paused {
            container: Some(container.clone()),
        };
        pause_container(&container)?;
        eprintln!(
            "froze {frozen_pod} with turn {} in its model call (lease until {lease})",
            turn.id
        );
        if tool_progress(&conv)? != (0, 0) {
            bail!(
                "HARNESS_SLOW: the model answer was stored before the pause took effect: {}",
                describe_turns(&[CHANNEL])
            );
        }

        let receiver = adapter_on(&peer_pod, &ch)?;
        let taken = wait_until(
            "a peer taking the frozen owner's turn",
            Duration::from_secs(120),
            Duration::from_secs(1),
            || Ok(the_turn(CHANNEL, &conv)?.filter(|t| t.owner != turn.owner)),
            || describe_turns(&[CHANNEL]),
        )?;
        eprintln!(
            "turn {} taken by {} ({})",
            turn.id,
            taken.owner,
            pod_of_instance(&taken.owner)?
        );
        let end = wait_end_once(&receiver.adapter, CHANNEL, &turn.id)?;
        assert!(end["error"].is_null(), "the peer completes the turn: {end}");
        let ended = wait_ended(CHANNEL, &conv, Duration::from_secs(60))?;
        assert_eq!(
            (ended.end_reason.as_str(), ended.resume_count),
            ("completed", 1),
            "{}",
            describe_turns(&[CHANNEL])
        );
        assert_eq!(
            tool_jobs_of_turn(TOOL, &turn.id)?.len(),
            1,
            "the peer ran the tool once"
        );
        // Thaw only once the frozen owner's lease has lapsed by the database clock: its lease clock is then stale for certain.
        wait_until(
            "the frozen owner's lease lapsed",
            Duration::from_secs(120),
            Duration::from_secs(1),
            || {
                Ok((psql_scalar(&format!(
                    "SELECT now() > '{lease}'::timestamptz + interval '5 seconds'"
                ))?
                .trim()
                    == "t")
                    .then_some(()))
            },
            || format!("lease until {lease}"),
        )?;
        paused.thaw()?;
        eprintln!("thawed {frozen_pod}");
        // The fenced end is read from the thawed process's counter while that process lives. A lock-session ping that timed out
        // during the freeze may fire the loss action (exit 70) right after the thaw, before the scrape: then the process's own
        // followed log (pod#restart count before the pause) must hold the `turn fenced` line of this turn.
        let log_key = format!("{frozen_pod}#{restarts_before}: ");
        let fenced_line = || -> Option<String> {
            logs.grep("turn fenced")
                .into_iter()
                .find(|l| l.starts_with(&log_key) && l.contains(&turn.id))
        };
        let evidence = wait_until(
            "the thawed process recording the fenced end",
            Duration::from_secs(90),
            Duration::from_secs(2),
            || {
                if let Some(line) = fenced_line() {
                    return Ok(Some(format!("log: {line}")));
                }
                // One transient kubectl error is "not yet", not the end of the wait (the deadline still bounds it).
                let Ok((restarts, _)) = coordinator_container_state(&frozen_pod) else {
                    return Ok(None);
                };
                if restarts != restarts_before {
                    // A new process: its counter started at zero and says nothing about the frozen one; only the log can.
                    return Ok(None);
                }
                let v = match fenced(&frozen_pod) {
                    Ok(v) => v,
                    Err(_) => return Ok(None),
                };
                if v > fenced_before {
                    ensure!(
                        v == fenced_before + 1.0,
                        "exactly the one frozen execution is fenced: {fenced_before} -> {v}"
                    );
                    return Ok(Some(format!(
                        "kubeclaw_turns_total{{outcome=\"fenced\"}} {fenced_before} -> {v}"
                    )));
                }
                Ok(None)
            },
            || {
                format!(
                    "fenced was {fenced_before}; container {:?} (restart count before the pause {restarts_before})",
                    coordinator_container_state(&frozen_pod)
                )
            },
        )?;
        eprintln!("the thawed process was fenced ({evidence})");
        // The thawed process held a tool-call answer; fenced, it wrote and sent nothing: still one Job, one tool row, one End.
        let jobs = tool_jobs_of_turn(TOOL, &turn.id)?;
        assert_eq!(
            jobs.len(),
            1,
            "the tool ran once across the takeover and the thaw: {jobs:?}"
        );
        assert_eq!(
            tool_progress(&conv)?,
            (1, 1),
            "one tool_use and one tool row"
        );
        let after = the_turn(CHANNEL, &conv)?;
        assert_eq!(
            after.as_ref().map(|t| (t.state.as_str(), t.resume_count)),
            Some(("ended", 1)),
            "{}",
            describe_turns(&[CHANNEL])
        );
        assert_eq!(
            unsettled_outbox(&[CHANNEL])?,
            0,
            "the fenced execution queued no frame"
        );
        assert_eq!(ends_for(&receiver.adapter, &turn.id)?.len(), 1, "one End");
        drop(entry);
        let _ = sent.join();
        Ok(())
    })();
    if r.is_err() {
        logs.failed();
    }
    r
}

#[test]
fn a_postgres_restart_makes_every_replica_exit_70_and_running_turns_resume_once() -> Result<()> {
    const CHANNELS: [&str; 3] = ["ha-failover-pg-0", "ha-failover-pg-1", "ha-failover-pg-2"];
    const TOOL: &str = "hapg";
    let pods = start()?;
    let logs = PodLogs::start("ha-failover-pg");
    let _clean = CleanOnExit::new(&CHANNELS);
    let r = (|| -> Result<()> {
        // One user per channel: a second seed for the same user would unlink the first channel's identity.
        let channels = seed_channels(&CHANNELS, USER, TOOL)?;
        // One running turn per replica, each entering through (and owned by) its own pod.
        let mut entries = Vec::new();
        let mut sent = Vec::new();
        let mut convs = Vec::new();
        for (pod, ch) in pods.iter().zip(&channels) {
            let a = adapter_on(pod, ch)?;
            let conv = unique("ha-pg");
            sent.push(a.adapter.say_in_background(
                NATIVE_USER,
                &conv,
                &hold(TOOL, 60),
                &unique("k"),
            ));
            entries.push(a);
            convs.push(conv);
        }
        let mut turns = Vec::new();
        for ((pod, ch), conv) in pods.iter().zip(&channels).zip(&convs) {
            let t = wait_inside_tool(&ch.id, conv)?;
            ensure!(
                turn_owner_pod(&t.id)?.as_deref() == Some(pod.as_str()),
                "{} owned by its entry pod {pod}: {}",
                t.id,
                describe_turns(&CHANNELS)
            );
            turns.push(t);
        }
        let before: Vec<u32> = pods
            .iter()
            .map(|p| coordinator_container_state(p).map(|s| s.0))
            .collect::<Result<_>>()?;
        eprintln!(
            "three turns running on {pods:?} (restart counts {before:?}); restarting postgres"
        );
        restart_postgres()?;

        for (pod, was) in pods.iter().zip(&before) {
            let (count, code) = wait_through(
                &format!("{pod}'s coordinator container restarted"),
                Duration::from_secs(240),
                Duration::from_secs(2),
                || Ok(coordinator_container_state(pod).ok().filter(|s| s.0 > *was)),
                || format!("{:?}", coordinator_container_state(pod)),
            )?;
            // The exit code is read from the process that held the turn, not from `lastState`: a restarted process that meets Postgres
            // still unreachable exits again (code 1) and overwrites `lastState` before a poll may see the 70. The followed log of the
            // run `{pod}#{was}` is that process's own: its lock-loss line is logged right before `process_loss_action` exits 70, and
            // no other path logs it.
            let key = format!("{pod}#{was}: ");
            let lost = wait_until(
                &format!("{pod}#{was} logging the lock-session loss (exit 70)"),
                Duration::from_secs(30),
                Duration::from_secs(1),
                || {
                    Ok(logs
                        .grep(LOCK_LOST_LINE)
                        .into_iter()
                        .find(|l| l.starts_with(&key)))
                },
                || format!("{pod}: restart count {count}, lastState exit code {code:?}"),
            )?;
            eprintln!("{pod} exited 70 on the database loss: {lost}");
        }
        drop(entries);
        for s in sent {
            let _ = s.join();
        }
        let ready = wait_ha_ready()?;
        eprintln!("replicas back: {ready:?}");

        let mut receivers = Vec::new();
        for ch in &channels {
            receivers.push(adapter_on(&ready[0], ch)?);
        }
        for ((ch, conv), turn) in channels.iter().zip(&convs).zip(&turns) {
            let ended = wait_ended(&ch.id, conv, Duration::from_secs(240))?;
            assert_eq!(ended.id, turn.id);
            assert_eq!(
                (ended.end_reason.as_str(), ended.resume_count),
                ("completed", 1),
                "each running turn spends one resume: {}",
                describe_turns(&CHANNELS)
            );
            let jobs = tool_jobs_of_turn(TOOL, &turn.id)?;
            assert_eq!(jobs.len(), 1, "{}: the tool ran once: {jobs:?}", turn.id);
        }
        for ((ch, r), turn) in channels.iter().zip(&receivers).zip(&turns) {
            let end = wait_end_once(&r.adapter, &ch.id, &turn.id)?;
            assert!(end["error"].is_null(), "{}: {end}", turn.id);
        }
        // The service recovered: a new turn on every channel completes.
        for (ch, r) in channels.iter().zip(&receivers) {
            let text = r.adapter.say(
                NATIVE_USER,
                &unique("ha-pg-after"),
                "after the restart",
                &unique("k"),
            )?;
            assert_eq!(
                text, "echo: after the restart",
                "{}: a turn after the restart",
                ch.id
            );
        }
        Ok(())
    })();
    if r.is_err() {
        logs.failed();
    }
    r
}
