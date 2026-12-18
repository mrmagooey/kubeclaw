// e2e/tests/ha_rolling.rs
//
// Coordinator HA R11 (docs/specs/2026-12-11-v2-coordinator-ha.md, section 9 "Full HA e2e suite"): stops, rollouts, scaling and
// singletons with THREE active replicas on the HA profile (`e2e/manifests-ha`, `KUBECLAW_E2E_COORDINATOR_REPLICAS=3`, fixture-less
// `kubeclaw-e2e-2`; drain 120 s, grace 165 s, RollingUpdate maxSurge 1 / maxUnavailable 0).
//
//   * `a_two_version_rolling_restart_under_load_resumes_each_turn_at_most_once`: the template is first rolled to drain 20 (so the pods
//     that are later replaced drain for 20 s), six conversations then hold a tool for 240 s (two per pod; longer than the whole roll
//     plus a drain, below the 300 s tool timeout; a resume closes the dangling call, so the hold does not lengthen the test), and the
//     template is rolled to `KUBECLAW_UNSTABLE_TEST_HOOKS=1` + `KUBECLAW_UNSTABLE_BINARY_VERSION=99.0.0` + drain 20. Every old pod's
//     drain cuts its turns; version-aware claiming (HA-D6) leaves the cut rows to the 99.0.0 pods. Every turn completes with
//     resume_count exactly 1 (at most once, and cut on every rolled pod), was resumed by a 99.0.0 instance and ran its tool once; no
//     End carries an error; `rollout status` ends.
//   * `a_sigterm_drains_queued_turns_to_peers`: two running turns and a queued one behind each on one pod; SIGTERM: /readyz says
//     `draining`, the queued rows lose their admitter, the running turns finish on the draining pod, the queued ones and an inbound
//     sent DURING the drain run on peers.
//   * `a_closed_adapter_reattaches_to_another_pod_not_the_draining_one`: the in-cluster device vehicle (Service-routed) is attached to
//     a pod that is kept draining by a held turn; SIGTERM closes its session and it reattaches to another pod while the draining pod is
//     still alive.
//   * `a_one_shot_and_a_cron_schedule_fire_exactly_once_across_a_leader_kill`: the leader also holds the instance's only session; it
//     is SIGKILLed and both schedules are made due at once; each fires exactly once (one turn, one allow audit row) and the cron one
//     advances, checked after two more scheduler passes on every replica. The scheduler is a CAS loop on every replica, not a leader
//     loop, and the schedules become due only after the kill: this proves exactly-once among the surviving CAS racers (with the
//     session holder gone, so the no-session escape fires them) after a failover; "not fired by the killed process" holds by
//     construction and is kept only as a sanity check.
//   * `a_background_job_is_supervised_once_across_a_leader_kill`: a background Job started on the leader; the leader is SIGKILLed; the
//     new leader adopts the row once (supervisor CAS), the Job is never recreated and its result is delivered once.
//   * `scaling_3_to_1_with_turns_running_loses_no_turn`: a running and a queued turn per pod; scale to 1; every turn completes
//     (the drains let the running ones finish where they run, queued ones move to the survivor) and every End is delivered.
//
// Races are forced by order (SIGTERM, SIGKILL, held tools), never by sleeps; every wait has a deadline. Coordinator logs are followed
// during the run (`PodLogs`) and printed on failure. Every test leaves the three replicas (and the template) as it found them; the
// file is retried whole (gate/whole-file-retry.txt).
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it on the HA profile with `--test-threads=1`.
mod support;

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use support::device::{device_env, DEVICE_INSTANCE};
use support::ha::*;
use support::replicas::{
    ensure_ha_profile, instance_of_pod, kill_container, leader_pod, metric_sum, pod_container_id,
    pod_exists, port_forward_to_pod, rollout_restart_coordinator, scale_coordinator,
    scrape_metrics, sigterm_pod, turn_owner_pod, wait_ha_ready, PodLogs,
};
use support::*;

const USER: &str = "ha-rolling-user";
const DRAIN_VAR: &str = "KUBECLAW_COORDINATOR_DRAIN_SECONDS";
const HOOKS_VAR: &str = "KUBECLAW_UNSTABLE_TEST_HOOKS";
const VERSION_VAR: &str = "KUBECLAW_UNSTABLE_BINARY_VERSION";
/// The drain of the HA component (`deploy/components/coordinator-ha`), put back after the rolling test.
const COMPONENT_DRAIN: &str = "120";
/// The rolling test's tool hold: longer than the whole roll plus the 20 s drain, below `TOOL_TIMEOUT_SECONDS` (300).
const ROLL_HOLD_SECONDS: u64 = 240;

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
            eprintln!("ha_rolling cleanup: the three replicas did not come back: {e:#}");
        }
    }
}

fn start() -> Result<Vec<String>> {
    ensure_control_plane()?;
    let pods = ensure_ha_profile()?;
    let _ring = shared_ring();
    Ok(pods)
}

/// Runs `body`; on an error the followed coordinator logs are printed when `logs` drops.
fn logged(logs: &PodLogs, body: impl FnOnce() -> Result<()>) -> Result<()> {
    let r = body();
    if r.is_err() {
        logs.failed();
    }
    r
}

fn the_turn(channel: &str, conv: &str) -> Result<Option<TurnRow>> {
    Ok(turns_in(channel, conv)?.into_iter().next())
}

/// Waits until the conversation's first turn runs inside its tool call; bails when the tool already returned.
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

/// Waits (through restarts) until every turn row of the conversation has ended; returns them in queue order.
fn wait_all_ended(
    channel: &str,
    conv: &str,
    want: usize,
    budget: Duration,
) -> Result<Vec<TurnRow>> {
    wait_through(
        &format!("{want} ended turn(s) in {channel}/{conv}"),
        budget,
        Duration::from_secs(1),
        || {
            let rows = turns_in(channel, conv)?;
            Ok((rows.len() == want && rows.iter().all(|t| t.state == "ended")).then_some(rows))
        },
        || describe_turns(&[channel]),
    )
}

fn wait_outbox_settled(channels: &[&str]) -> Result<()> {
    wait_through(
        "the outbox settled (every frame acked)",
        Duration::from_secs(120),
        Duration::from_secs(2),
        || Ok((unsettled_outbox(channels)? == 0).then_some(())),
        || {
            let list = channels.join("','");
            format!("{:?}", psql_scalar(&format!("SELECT string_agg(channel_instance_id || ' ' || kind || ' ' || state, ', ') FROM channel_outbound WHERE channel_instance_id IN ('{list}')")))
        },
    )
}

/// Waits until `/readyz` of the pod behind `local_port` answers 503 `draining`.
fn wait_draining(pod: &str, local_port: u16) -> Result<()> {
    wait_through(
        &format!("{pod} /readyz answering 503 draining"),
        Duration::from_secs(30),
        Duration::from_millis(300),
        || Ok((readyz(local_port)? == (503, "draining".to_string())).then_some(())),
        || format!("{:?}", readyz(local_port)),
    )
}

// ---------------------------------------------------------------------------------------------------------------------------
// Two-version rolling restart under load.
// ---------------------------------------------------------------------------------------------------------------------------

/// Rolls the template back to the component's settings on drop (hooks and version unset, drain 120); a no-op template change when the
/// test never changed it.
struct RestoreTemplate;

impl Drop for RestoreTemplate {
    fn drop(&mut self) {
        let unset_hooks = format!("{HOOKS_VAR}-");
        let unset_version = format!("{VERSION_VAR}-");
        if let Err(e) = rollout_restart_coordinator(&[
            (unset_hooks.as_str(), ""),
            (unset_version.as_str(), ""),
            (DRAIN_VAR, COMPONENT_DRAIN),
        ]) {
            eprintln!("ha_rolling cleanup: restoring the coordinator template failed: {e:#}");
        }
    }
}

#[test]
fn a_two_version_rolling_restart_under_load_resumes_each_turn_at_most_once() -> Result<()> {
    const CHANNELS: [&str; 3] = [
        "ha-rolling-roll-0",
        "ha-rolling-roll-1",
        "ha-rolling-roll-2",
    ];
    const TOOL: &str = "haroll";
    start()?;
    let _restore = RestoreTemplate;
    let logs = PodLogs::start("ha-rolling-roll");
    let _clean = CleanOnExit::new(&CHANNELS);
    logged(&logs, || {
        // One user per channel: a second seed for the same user would unlink the first channel's identity.
        let channels = seed_channels(&CHANNELS, USER, TOOL)?;
        // Pre-roll: the pods the main roll replaces must drain for 20 s (a pod drains with its own template's window).
        let pre = rollout_restart_coordinator(&[(DRAIN_VAR, "20")])?;
        let pods = wait_ha_ready()?;
        eprintln!("pre-roll to drain 20 took {pre:?}; pods {pods:?}");

        // Six conversations, two per pod, each holding its tool for 60 s (longer than the 20 s drain).
        let mut entries = Vec::new();
        let mut sent = Vec::new();
        let mut convs: Vec<(usize, String)> = Vec::new();
        for (i, (pod, ch)) in pods.iter().zip(&channels).enumerate() {
            let a = adapter_on(pod, ch)?;
            for _ in 0..2 {
                let conv = unique("ha-roll");
                sent.push(a.adapter.say_in_background(
                    NATIVE_USER,
                    &conv,
                    &hold(TOOL, ROLL_HOLD_SECONDS),
                    &unique("k"),
                ));
                convs.push((i, conv));
            }
            entries.push(a);
        }
        let mut turns = Vec::new();
        for (i, conv) in &convs {
            let t = wait_inside_tool(CHANNELS[*i], conv)?;
            ensure!(
                turn_owner_pod(&t.id)?.as_deref() == Some(pods[*i].as_str()),
                "{} owned by its entry pod: {}",
                t.id,
                describe_turns(&CHANNELS)
            );
            turns.push(t);
        }
        eprintln!("six turns inside their tools on {pods:?}; rolling to version 99.0.0");
        let rolled = rollout_restart_coordinator(&[
            (HOOKS_VAR, "1"),
            (VERSION_VAR, "99.0.0"),
            (DRAIN_VAR, "20"),
        ])?;
        eprintln!("rollout status completed after {rolled:?}");
        drop(entries);
        for s in sent {
            let _ = s.join();
        }

        let mut ended = Vec::new();
        for (i, conv) in &convs {
            let rows = wait_all_ended(CHANNELS[*i], conv, 1, Duration::from_secs(300))?;
            ended.push(rows[0].clone());
        }
        for (t, e) in turns.iter().zip(&ended) {
            assert_eq!(e.id, t.id);
            assert_eq!(
                e.end_reason,
                "completed",
                "no turn ends in error: {}",
                describe_turns(&CHANNELS)
            );
            assert!(
                e.resume_count <= 1,
                "{} was resumed {} times: {}",
                e.id,
                e.resume_count,
                describe_turns(&CHANNELS)
            );
            // The hold outlasts the whole roll plus the 20 s drain of every old pod, so every turn's pod cut it.
            assert_eq!(
                e.resume_count, 1,
                "{} was not cut by its pod's drain: the roll took {rolled:?}, the hold is {ROLL_HOLD_SECONDS} s and the drain 20 s, so \
                 every old pod was terminated with this turn still in its tool: {}",
                e.id,
                describe_turns(&CHANNELS)
            );
            let jobs = tool_jobs_of_turn(TOOL, &t.id)?;
            assert_eq!(
                jobs.len(),
                1,
                "{}: the tool ran once (a resume closes the call): {jobs:?}",
                t.id
            );
            if e.resume_count == 1 {
                let version = psql_scalar(&format!(
                    "SELECT binary_version FROM coordinator_instance WHERE id = '{}'",
                    e.owner
                ))?;
                assert_eq!(
                    version.trim(),
                    "99.0.0",
                    "{} was resumed by an old-version pod: {}",
                    e.id,
                    describe_turns(&CHANNELS)
                );
            }
        }
        let resumed = ended.iter().filter(|e| e.resume_count == 1).count();
        ensure!(
            resumed >= 1,
            "no turn was cut by a drain, so the assertion is vacuous: the roll took {rolled:?}; the first new pod must be Ready within \
             {ROLL_HOLD_SECONDS} s of the holds' start, minus the 20 s drain. {}",
            describe_turns(&CHANNELS)
        );
        eprintln!("{resumed} of 6 turns resumed once, the rest completed where they ran");

        // Every End reaches the channel without an error: an adapter per channel on a new pod receives what is still stored.
        let new_pods = wait_ha_ready()?;
        let mut receivers = Vec::new();
        for ch in &channels {
            receivers.push(adapter_on(&new_pods[0], ch)?);
        }
        wait_outbox_settled(&CHANNELS)?;
        for r in &receivers {
            for e in r.adapter.unsolicited()? {
                if turns.iter().any(|t| e["turn_id"] == t.id.as_str()) {
                    assert!(
                        e["error"].is_null(),
                        "an End of the rolled turns carries an error: {e}"
                    );
                }
            }
        }
        Ok(())
    })
}

// ---------------------------------------------------------------------------------------------------------------------------
// SIGTERM drain.
// ---------------------------------------------------------------------------------------------------------------------------

#[test]
fn a_sigterm_drains_queued_turns_to_peers() -> Result<()> {
    const CHANNEL: &str = "ha-rolling-drain";
    const TOOL: &str = "hadrain";
    let pods = start()?;
    let logs = PodLogs::start("ha-rolling-drain");
    let _clean = CleanOnExit::new(&[CHANNEL]);
    logged(&logs, || {
        let ch = seed_channel(CHANNEL, USER, TOOL, &[])?;
        let draining = pods[0].clone();
        let me = instance_of_pod(&draining)?
            .ok_or_else(|| anyhow!("no live instance row for {draining}"))?;
        let entry = adapter_on(&draining, &ch)?;
        // Two conversations: a running turn held 60 s (well inside the 120 s drain, and long enough to cover the setup after SIGTERM
        // while the during-drain inbound still needs the session those turns keep open) and a queued turn behind it.
        let convs = [unique("ha-drain-a"), unique("ha-drain-b")];
        let mut sent = Vec::new();
        for c in &convs {
            sent.push(entry.adapter.say_in_background(
                NATIVE_USER,
                c,
                &hold(TOOL, 60),
                &unique("k"),
            ));
        }
        for c in &convs {
            wait_inside_tool(CHANNEL, c)?;
        }
        for c in &convs {
            sent.push(entry.adapter.say_in_background(
                NATIVE_USER,
                c,
                "queued behind the hold",
                &unique("k"),
            ));
        }
        for c in &convs {
            wait_until(
                &format!("{c}: the second turn queued with this pod as its admitter"),
                Duration::from_secs(30),
                Duration::from_millis(300),
                || {
                    let rows = turns_in(CHANNEL, c)?;
                    Ok((rows.len() == 2
                        && rows[0].state == "running"
                        && rows[1].state == "queued"
                        && rows[1].admitted_by == me)
                        .then_some(()))
                },
                || describe_turns(&[CHANNEL]),
            )?;
        }
        let health = port_forward_to_pod(&draining, 9001)?;
        sigterm_pod(&draining)?;
        wait_draining(&draining, health.local_port)?;
        let since = psql_scalar(&format!(
            "SELECT coalesce(draining_since::text, '') FROM coordinator_instance WHERE id = '{me}'"
        ))?;
        ensure!(
            !since.trim().is_empty(),
            "the draining row is written (draining_since)"
        );
        for c in &convs {
            wait_until(
                &format!("{c}: the queued turn no longer admitted by the draining pod"),
                Duration::from_secs(30),
                Duration::from_millis(300),
                || {
                    Ok(turns_in(CHANNEL, c)?
                        .get(1)
                        .filter(|t| t.admitted_by != me)
                        .map(|_| ()))
                },
                || describe_turns(&[CHANNEL]),
            )?;
        }
        // An inbound that reaches the draining pod (its session stays open while its turns of this instance run) is stored for a peer.
        let during = unique("ha-drain-during");
        let during_sent = entry.adapter.say_in_background(
            NATIVE_USER,
            &during,
            "sent during the drain",
            &unique("k"),
        );
        let appeared = wait_until(
            "the during-drain inbound stored",
            Duration::from_secs(30),
            Duration::from_millis(300),
            || {
                if !turns_in(CHANNEL, &during)?.is_empty() {
                    return Ok(Some(true));
                }
                Ok(during_sent.is_finished().then_some(false))
            },
            || describe_turns(&[CHANNEL]),
        )?;
        if !appeared {
            let outcome = during_sent.join();
            bail!(
                "the during-drain inbound was never stored; its send ended with {outcome:?} (the session to the draining pod stays \
                 open only while its held turns run): {}",
                describe_turns(&[CHANNEL])
            );
        }
        // The inbound reached the drainer only because its held turns were still running then (decision 10); if they had ended,
        // the session would have closed and this test would not prove anything about a draining replica's inbounds.
        for c in &convs {
            if turns_in(CHANNEL, c)?.first().map(|t| t.state.as_str()) != Some("running") {
                bail!(
                    "HARNESS_SLOW: the held turn of {c} ended before the during-drain inbound was stored: {}",
                    describe_turns(&[CHANNEL])
                );
            }
        }
        sent.push(during_sent);
        let first_running: Vec<String> = convs
            .iter()
            .map(|c| Ok::<_, anyhow::Error>(turns_in(CHANNEL, c)?[0].id.clone()))
            .collect::<Result<_>>()?;

        let mut all = Vec::new();
        for c in &convs {
            all.push(wait_all_ended(CHANNEL, c, 2, Duration::from_secs(180))?);
        }
        let during_rows = wait_all_ended(CHANNEL, &during, 1, Duration::from_secs(180))?;
        for (rows, held) in all.iter().zip(&first_running) {
            assert_eq!(&rows[0].id, held);
            assert_eq!(
                (
                    rows[0].end_reason.as_str(),
                    rows[0].resume_count,
                    rows[0].owner.as_str()
                ),
                ("completed", 0, me.as_str()),
                "the running turn finished on the draining pod within the window: {}",
                describe_turns(&[CHANNEL])
            );
            assert_eq!(
                (rows[1].end_reason.as_str(), rows[1].resume_count),
                ("completed", 0),
                "{}",
                describe_turns(&[CHANNEL])
            );
            assert_ne!(
                rows[1].owner,
                me,
                "the queued turn ran on a peer: {}",
                describe_turns(&[CHANNEL])
            );
        }
        assert_eq!(
            during_rows[0].end_reason,
            "completed",
            "{}",
            describe_turns(&[CHANNEL])
        );
        assert_ne!(
            during_rows[0].owner,
            me,
            "an inbound received during the drain runs on a peer: {}",
            describe_turns(&[CHANNEL])
        );
        drop(health);
        drop(entry);
        for s in sent {
            let _ = s.join();
        }
        wait_until(
            &format!("{draining} gone"),
            Duration::from_secs(200),
            Duration::from_secs(2),
            || Ok((!pod_exists(&draining)?).then_some(())),
            || format!("{draining} still exists"),
        )?;
        ensure!(
            !logs.grep("drain finished").is_empty(),
            "the draining pod logged the end of its drain"
        );
        let pods = wait_ha_ready()?;
        let _receiver = adapter_on(&pods[0], &ch)?;
        wait_outbox_settled(&[CHANNEL])
    })
}

// ---------------------------------------------------------------------------------------------------------------------------
// Adapter reattach during a drain.
// ---------------------------------------------------------------------------------------------------------------------------

/// `(pod, instance)` of the current session of the device instance: the newest session row on a live replica.
fn device_session() -> Result<Option<(String, String)>> {
    let v = psql_scalar(&format!(
        "SELECT ci.pod_name || '|' || cs.instance FROM channel_session cs JOIN coordinator_instance ci ON ci.id = cs.instance \
         WHERE cs.channel_instance_id = '{DEVICE_INSTANCE}' AND ci.stopped_at IS NULL AND ci.last_seen_at > now() - interval '15 seconds' \
         ORDER BY cs.attach_seq DESC LIMIT 1"
    ))?;
    Ok(v.trim()
        .split_once('|')
        .map(|(p, i)| (p.to_string(), i.to_string())))
}

#[test]
fn a_closed_adapter_reattaches_to_another_pod_not_the_draining_one() -> Result<()> {
    const CHANNEL: &str = "ha-rolling-reattach";
    const TOOL: &str = "hareattach";
    start()?;
    let logs = PodLogs::start("ha-rolling-reattach");
    let _clean = CleanOnExit::new(&[CHANNEL]);
    logged(&logs, || {
        let env = device_env();
        let warm = env.say("e2e-user", &unique("ha-reattach-warm"), "hello")?;
        ensure!(
            warm.error_code.is_none() && warm.text == "echo: hello",
            "the vehicle answers before the drain: {warm:?}"
        );
        let (draining, old_instance) = device_session()?
            .ok_or_else(|| anyhow!("the device vehicle has no current session"))?;
        eprintln!("the device vehicle is attached to {draining} (instance {old_instance})");

        // A turn of another instance held 45 s on that pod keeps the pod in its drain (alive, not ready) while the vehicle moves.
        let ch = seed_channel(CHANNEL, USER, TOOL, &[])?;
        let holder = adapter_on(&draining, &ch)?;
        let conv = unique("ha-reattach-hold");
        let sent =
            holder
                .adapter
                .say_in_background(NATIVE_USER, &conv, &hold(TOOL, 45), &unique("k"));
        let held = wait_inside_tool(CHANNEL, &conv)?;
        ensure!(
            held.owner == old_instance,
            "the held turn runs on the vehicle's pod: {}",
            describe_turns(&[CHANNEL])
        );

        let health = port_forward_to_pod(&draining, 9001)?;
        sigterm_pod(&draining)?;
        wait_draining(&draining, health.local_port)?;
        let (new_pod, new_instance) = wait_through(
            "the device vehicle attached to another instance",
            Duration::from_secs(90),
            Duration::from_millis(500),
            || Ok(device_session()?.filter(|(_, i)| *i != old_instance)),
            || format!("{:?}", device_session()),
        )?;
        // The move happened while the draining pod was alive and still draining: its held turn was still running there.
        let still = the_turn(CHANNEL, &conv)?;
        if still.as_ref().map(|t| t.state.as_str()) != Some("running") || !pod_exists(&draining)? {
            bail!("HARNESS_SLOW: the held turn ended (or the pod went) before the vehicle reattached: {}", describe_turns(&[CHANNEL]));
        }
        assert_eq!(
            readyz(health.local_port)?,
            (503, "draining".to_string()),
            "the old pod is still draining"
        );
        assert_ne!(new_pod, draining, "the vehicle reattached to another pod");
        eprintln!(
            "the device vehicle moved from {draining} to {new_pod} (instance {new_instance})"
        );
        wait_until(
            "no device session left on the draining instance",
            Duration::from_secs(30),
            Duration::from_millis(500),
            || {
                let n = psql_scalar(&format!("SELECT count(*) FROM channel_session WHERE channel_instance_id = '{DEVICE_INSTANCE}' AND instance = '{old_instance}'"))?;
                Ok((n.trim() == "0").then_some(()))
            },
            || format!("{:?}", device_session()),
        )?;
        let reply_conv = unique("ha-reattach-after");
        let reply = env.say("e2e-user", &reply_conv, "after the move")?;
        assert!(
            reply.error_code.is_none() && reply.text == "echo: after the move",
            "the vehicle works through the new pod: {reply:?}"
        );
        let owner = turn_owner_pod(&reply.turn_id)?;
        assert_ne!(
            owner.as_deref(),
            Some(draining.as_str()),
            "the new turn did not run on the draining pod"
        );

        let rows = wait_all_ended(CHANNEL, &conv, 1, Duration::from_secs(120))?;
        assert_eq!(
            (rows[0].end_reason.as_str(), rows[0].resume_count),
            ("completed", 0),
            "the drain let the held turn finish: {}",
            describe_turns(&[CHANNEL])
        );
        drop(health);
        drop(holder);
        let _ = sent.join();
        Ok(())
    })
}

// ---------------------------------------------------------------------------------------------------------------------------
// Singletons across a leader kill.
// ---------------------------------------------------------------------------------------------------------------------------

/// `kubeclaw_loop_passes_total{loop="scheduler"}` of a pod.
fn scheduler_passes(pod: &str) -> Result<f64> {
    Ok(metric_sum(
        &scrape_metrics(pod)?,
        "kubeclaw_loop_passes_total",
        &[("loop", "scheduler")],
    ))
}

fn create_schedule(
    adapter: &ChannelHttpProcess,
    conv: &str,
    args: serde_json::Value,
) -> Result<String> {
    let reply = adapter.say(
        NATIVE_USER,
        conv,
        &format!("CALL_TOOL:kubeclaw/schedule_turn:{args}"),
        &unique("k"),
    )?;
    let v = first_json_object(&reply).with_context(|| format!("schedule_turn reply: {reply:?}"))?;
    v["schedule_id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("no schedule_id in {reply}"))
}

/// Removes the schedules (and their `schedule-invoke-*` roles and audit rows) on drop.
struct Schedules(Vec<String>);

impl Drop for Schedules {
    fn drop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        let ids = self.0.join("','");
        for sql in [
            format!("DELETE FROM role WHERE EXISTS (SELECT 1 FROM unnest(ARRAY['{ids}']) s(id) WHERE role.name LIKE 'schedule-invoke-' || s.id || '-%')"),
            format!("DELETE FROM schedule WHERE id::text IN ('{ids}')"),
            format!("DELETE FROM authz_audit WHERE resource IN (SELECT 'schedule:' || x FROM unnest(ARRAY['{ids}']) x)"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("ha_rolling cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

#[test]
fn a_one_shot_and_a_cron_schedule_fire_exactly_once_across_a_leader_kill() -> Result<()> {
    const CHANNEL: &str = "ha-rolling-sched";
    start()?;
    let logs = PodLogs::start("ha-rolling-sched");
    let _clean = CleanOnExit::new(&[CHANNEL]);
    let mut schedules = Schedules(Vec::new());
    logged(&logs, || {
        let credential = seed_e2e_fixture(CHANNEL, USER, &["kubeclaw/schedule_turn"], &[])?;
        let ch = HaChannel {
            id: CHANNEL.into(),
            user: USER.into(),
            credential_file: write_temp_credential(CHANNEL, &credential),
        };
        let leader = leader_pod(Duration::from_secs(60))?;
        let old_instance = instance_of_pod(&leader)?
            .ok_or_else(|| anyhow!("no live instance row for the leader {leader}"))?;
        // The leader holds the instance's only session, so the kill also takes the session holder (schedules then fire anywhere).
        let entry = adapter_on(&leader, &ch)?;
        let (one_conv, cron_conv) = (unique("ha-sched-once"), unique("ha-sched-cron"));
        let far = (chrono::Utc::now() + chrono::Duration::seconds(900)).to_rfc3339();
        let once = create_schedule(
            &entry.adapter,
            &one_conv,
            serde_json::json!({"payload": "one-shot fired", "at": far}),
        )?;
        schedules.0.push(once.clone());
        let cron = create_schedule(
            &entry.adapter,
            &cron_conv,
            serde_json::json!({"payload": "cron fired", "cron": "0 0 * * * *"}),
        )?;
        schedules.0.push(cron.clone());
        let ids = format!("'{once}','{cron}'");

        eprintln!(
            "killing the leader {leader} (instance {old_instance}), then making both schedules due"
        );
        kill_container(&pod_container_id(&leader)?)?;
        drop(entry);
        psql_scalar(&format!(
            "UPDATE schedule SET next_fire_at = now() - interval '1 minute' WHERE id IN ({ids})"
        ))?;
        let describe = || {
            format!(
                "{:?}\n{}",
                psql_scalar(&format!("SELECT string_agg(id || ' last_turn=' || coalesce(last_turn_id::text, '-') || ' next=' || coalesce(next_fire_at::text, '-') || ' failed=' || coalesce(failed_reason, '-'), ', ') FROM schedule WHERE id IN ({ids})")),
                describe_turns(&[CHANNEL])
            )
        };
        wait_through(
            "both schedules fired",
            Duration::from_secs(150),
            Duration::from_secs(2),
            || {
                Ok((psql_scalar(&format!("SELECT count(*) FROM schedule WHERE id IN ({ids}) AND last_turn_id IS NOT NULL"))?.trim() == "2").then_some(()))
            },
            describe,
        )?;
        let pods = wait_ha_ready()?;
        let new_leader = leader_pod(Duration::from_secs(90))?;
        let new_instance = instance_of_pod(&new_leader)?.unwrap_or_default();
        ensure!(
            new_instance != old_instance,
            "the killed process still leads"
        );
        eprintln!("new leader {new_leader} (instance {new_instance})");
        // Two more scheduler passes on every replica: a second firing by any of them would be visible by then.
        let base: Vec<f64> = pods
            .iter()
            .map(|p| scheduler_passes(p))
            .collect::<Result<_>>()?;
        for (p, b) in pods.iter().zip(&base) {
            wait_until(
                &format!("two more scheduler passes on {p}"),
                Duration::from_secs(60),
                Duration::from_secs(1),
                || Ok((scheduler_passes(p)? >= b + 2.0).then_some(())),
                || format!("{:?} (was {b})", scheduler_passes(p)),
            )?;
        }
        for (id, conv) in [(&once, &one_conv), (&cron, &cron_conv)] {
            let turns = psql_scalar(&format!("SELECT count(*) FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' AND kind = 'scheduled'"))?;
            assert_eq!(
                turns.trim(),
                "1",
                "schedule {id} fired {turns} time(s): {}",
                describe()
            );
            let allows = psql_scalar(&format!("SELECT count(*) FROM authz_audit WHERE resource = 'schedule:{id}' AND verdict = 'allow'"))?;
            assert_eq!(
                allows.trim(),
                "1",
                "schedule {id} has {allows} allow audit row(s)"
            );
            let owner = psql_scalar(&format!("SELECT owner_instance::text FROM turn WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' AND kind = 'scheduled'"))?;
            assert_ne!(
                owner.trim(),
                old_instance,
                "a scheduled turn was fired by the killed process"
            );
        }
        let advanced = psql_scalar(&format!(
            "SELECT next_fire_at > now() FROM schedule WHERE id = '{cron}'"
        ))?;
        assert_eq!(
            advanced.trim(),
            "t",
            "the cron schedule advanced past now: {}",
            describe()
        );
        Ok(())
    })
}

/// Cancels and deletes the background task row and its Job on drop (also on panic); `clean_channels` does not touch `task`.
struct TaskCleanup(std::cell::RefCell<Option<String>>);

impl Drop for TaskCleanup {
    fn drop(&mut self) {
        let Some(id) = self.0.borrow().clone() else {
            return;
        };
        for sql in [
            format!("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:e2e-cleanup', cancel_reason = 'e2e' WHERE id = '{id}' AND status = 'running'"),
            format!("DELETE FROM task WHERE id = '{id}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("ha_rolling cleanup failed ({sql}): {e:#}");
            }
        }
        let job = format!("kubeclaw-bg-{id}");
        if let Err(e) = kubectl(&[
            "-n",
            NAMESPACE,
            "delete",
            "job",
            &job,
            "--ignore-not-found",
            "--wait=false",
        ]) {
            eprintln!("ha_rolling cleanup: deleting the background Job failed: {e:#}");
        }
    }
}

#[test]
fn a_background_job_is_supervised_once_across_a_leader_kill() -> Result<()> {
    const CHANNEL: &str = "ha-rolling-bg";
    const TOOL: &str = "habg";
    start()?;
    let logs = PodLogs::start("ha-rolling-bg");
    let _clean = CleanOnExit::new(&[CHANNEL]);
    let task = TaskCleanup(std::cell::RefCell::new(None));
    let task_id = &task.0;
    let r = logged(&logs, || {
        let caps: &[(&str, &str, &[&str])] = &[];
        let tool_arg = format!("{TOOL}:{SLOW_IMAGE}:");
        let background_arg = format!("{TOOL}:300");
        let credential = seed_e2e_fixture_with_capability_and(
            CHANNEL,
            USER,
            &[&format!("tool:{TOOL}")],
            caps,
            &[
                "--register-tool",
                &tool_arg,
                "--tool-background",
                &background_arg,
            ],
        )?;
        let ch = HaChannel {
            id: CHANNEL.into(),
            user: USER.into(),
            credential_file: write_temp_credential(CHANNEL, &credential),
        };
        let leader = leader_pod(Duration::from_secs(60))?;
        let old_instance = instance_of_pod(&leader)?
            .ok_or_else(|| anyhow!("no live instance row for the leader {leader}"))?;
        let entry = adapter_on(&leader, &ch)?;
        let conv = unique("ha-bg");
        let reply = entry.adapter.say(
            NATIVE_USER,
            &conv,
            &format!(r#"CALL_TOOL:{TOOL}:{{"seconds":60,"echo":"ha-bg"}}"#),
            &unique("k"),
        )?;
        let rest = reply
            .split("task ")
            .nth(1)
            .ok_or_else(|| anyhow!("no task handle in: {reply}"))?;
        let id = rest
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string();
        ensure!(
            reply.contains(&format!("task {id} started: background tool {TOOL}")),
            "unexpected handle text: {reply}"
        );
        *task_id.borrow_mut() = Some(id.clone());
        let job = format!("kubeclaw-bg-{id}");
        let column = |c: &str| {
            psql_scalar(&format!("SELECT {c} FROM task WHERE id = '{id}'"))
                .map(|v| v.trim().to_string())
        };
        let mut uids = BTreeSet::new();
        let sample = |uids: &mut BTreeSet<String>| {
            if let Ok(u) = kubectl(&[
                "-n",
                NAMESPACE,
                "get",
                "job",
                &job,
                "-o",
                "jsonpath={.metadata.uid}",
            ]) {
                if !u.trim().is_empty() {
                    uids.insert(u.trim().to_string());
                }
            }
        };
        wait_until(
            "the background Job fed",
            Duration::from_secs(120),
            Duration::from_millis(500),
            || {
                sample(&mut uids);
                let fed = kubectl(&[
                    "-n",
                    NAMESPACE,
                    "get",
                    "job",
                    &job,
                    "-o",
                    "jsonpath={.metadata.annotations.kubeclaw\\.io/fed}",
                ])
                .unwrap_or_default();
                Ok((fed.trim() == "true").then_some(()))
            },
            || {
                format!(
                    "task {:?}",
                    column("status || ' supervisor=' || coalesce(supervisor_instance::text, '-')")
                )
            },
        )?;
        let supervisor = column("supervisor_instance::text")?;
        ensure!(supervisor == old_instance, "the Job started on the leader is supervised there (supervisor {supervisor}, leader {old_instance})");

        eprintln!(
            "killing the leader {leader} (instance {old_instance}) while it supervises task {id}"
        );
        kill_container(&pod_container_id(&leader)?)?;
        drop(entry);
        let pods = wait_ha_ready()?;
        let receiver_pod = pods
            .iter()
            .find(|p| **p != leader)
            .cloned()
            .ok_or_else(|| anyhow!("no pod other than {leader}"))?;
        let receiver = adapter_on(&receiver_pod, &ch)?;
        let adopted = wait_through(
            "the new leader adopting the task (supervisor CAS)",
            Duration::from_secs(120),
            Duration::from_secs(1),
            || {
                sample(&mut uids);
                let s = column("supervisor_instance::text")?;
                Ok((!s.is_empty() && s != old_instance).then_some(s))
            },
            || {
                format!(
                    "task {:?}",
                    column("status || ' supervisor=' || coalesce(supervisor_instance::text, '-')")
                )
            },
        )?;
        let new_leader = leader_pod(Duration::from_secs(60))?;
        let leader_instance = instance_of_pod(&new_leader)?.unwrap_or_default();
        assert_eq!(
            adopted, leader_instance,
            "the leader adopted the orphaned Job ({new_leader})"
        );
        let header = format!("[background task {id} from tool {TOOL} finished: completed;");
        let follow_ups = |r: &ChannelHttpProcess| -> Result<usize> {
            Ok(r.unsolicited()?
                .iter()
                .filter(|e| e["text"].as_str().is_some_and(|t| t.contains(&header)))
                .count())
        };
        wait_through(
            "the follow-up delivered",
            Duration::from_secs(180),
            Duration::from_secs(2),
            || {
                sample(&mut uids);
                Ok((follow_ups(&receiver.adapter)? >= 1).then_some(()))
            },
            || {
                format!(
                    "task {:?}; adapter log:\n{}",
                    column("status || ' / ' || delivery_status"),
                    receiver.adapter.log()
                )
            },
        )?;
        wait_outbox_settled(&[CHANNEL])?;
        assert_eq!(
            follow_ups(&receiver.adapter)?,
            1,
            "the result is delivered once"
        );
        assert_eq!(column("status")?, "completed");
        assert_eq!(
            column("supervisor_instance::text")?,
            adopted,
            "adopted once, never moved again"
        );
        assert_eq!(uids.len(), 1, "the Job was never recreated: {uids:?}");
        let results = psql_scalar(&format!("SELECT count(*) FROM turn WHERE channel_instance_id = '{CHANNEL}' AND kind = 'task_result'"))?;
        assert_eq!(
            results.trim(),
            "1",
            "one task_result turn: {}",
            describe_turns(&[CHANNEL])
        );
        Ok(())
    });
    r
}

// ---------------------------------------------------------------------------------------------------------------------------
// Scale 3 -> 1.
// ---------------------------------------------------------------------------------------------------------------------------

/// Scales back to three on drop.
struct ScaleBack;

impl Drop for ScaleBack {
    fn drop(&mut self) {
        if let Err(e) = scale_coordinator(3) {
            eprintln!("ha_rolling cleanup: scaling back to 3 failed: {e:#}");
        }
    }
}

#[test]
fn scaling_3_to_1_with_turns_running_loses_no_turn() -> Result<()> {
    const CHANNELS: [&str; 3] = [
        "ha-rolling-scale-0",
        "ha-rolling-scale-1",
        "ha-rolling-scale-2",
    ];
    const TOOL: &str = "hascale";
    let pods = start()?;
    let logs = PodLogs::start("ha-rolling-scale");
    let _clean = CleanOnExit::new(&CHANNELS);
    let _back = ScaleBack;
    logged(&logs, || {
        // One user per channel: a second seed for the same user would unlink the first channel's identity.
        let channels = seed_channels(&CHANNELS, USER, TOOL)?;
        // Per pod: a turn held 30 s (shorter than the 120 s drain) and a queued turn behind it, both entering through that pod.
        let mut entries = Vec::new();
        let mut sent = Vec::new();
        let mut convs = Vec::new();
        for (pod, ch) in pods.iter().zip(&channels) {
            let a = adapter_on(pod, ch)?;
            let conv = unique("ha-scale");
            sent.push(a.adapter.say_in_background(
                NATIVE_USER,
                &conv,
                &hold(TOOL, 30),
                &unique("k"),
            ));
            entries.push(a);
            convs.push(conv);
        }
        for ((pod, ch), conv) in pods.iter().zip(&channels).zip(&convs) {
            let t = wait_inside_tool(&ch.id, conv)?;
            ensure!(
                turn_owner_pod(&t.id)?.as_deref() == Some(pod.as_str()),
                "{} owned by its entry pod: {}",
                t.id,
                describe_turns(&CHANNELS)
            );
        }
        for ((a, ch), conv) in entries.iter().zip(&channels).zip(&convs) {
            sent.push(a.adapter.say_in_background(
                NATIVE_USER,
                conv,
                "queued behind the hold",
                &unique("k"),
            ));
            wait_until(
                &format!("{conv}: the second turn queued"),
                Duration::from_secs(30),
                Duration::from_millis(300),
                || {
                    Ok(turns_in(&ch.id, conv)?
                        .get(1)
                        .filter(|t| t.state == "queued")
                        .map(|_| ()))
                },
                || describe_turns(&CHANNELS),
            )?;
        }
        eprintln!("a running and a queued turn on each of {pods:?}; scaling to 1");
        let survivor = scale_coordinator(1)?;
        eprintln!("survivor {survivor:?}");
        drop(entries);
        for s in sent {
            let _ = s.join();
        }
        for (ch, conv) in channels.iter().zip(&convs) {
            let rows = wait_all_ended(&ch.id, conv, 2, Duration::from_secs(240))?;
            for t in &rows {
                assert_eq!(
                    (t.end_reason.as_str(), t.resume_count),
                    ("completed", 0),
                    "no turn lost or cut: {}",
                    describe_turns(&CHANNELS)
                );
            }
            assert_eq!(
                tool_jobs_of_turn(TOOL, &rows[0].id)?.len(),
                1,
                "{}: the tool ran once",
                rows[0].id
            );
        }
        let mut receivers = Vec::new();
        for ch in &channels {
            receivers.push(adapter_on(&survivor[0], ch)?);
        }
        wait_outbox_settled(&CHANNELS)?;
        let text = receivers[0].adapter.say(
            NATIVE_USER,
            &unique("ha-scale-after"),
            "after the scale-down",
            &unique("k"),
        )?;
        assert_eq!(text, "echo: after the scale-down", "the survivor serves");
        Ok(())
    })
}
