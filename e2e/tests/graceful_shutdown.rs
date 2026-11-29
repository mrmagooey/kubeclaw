// e2e/tests/graceful_shutdown.rs
//
// The broker and coordinator run as PID 1 in distroless containers, where
// Linux does not apply a signal's default action: before they installed a
// SIGTERM handler the kubelet waited the full 30 s terminationGracePeriod
// before SIGKILL, so after `rollout restart` the OLD pod lingered ~40 s.
// They now stop accepting, drain, and exit 0 on SIGTERM; this asserts the old
// pod's TERMINATION phase (deletionTimestamp set -> pod gone) is short: < 8 s
// for the broker, < 12 s for the coordinator (5 s intentional gRPC session
// grace + margin). The broker is restarted with channel-matrix scaled to 0:
// its /sync long-poll would otherwise hold the drain to its 20 s deadline
// (see `MatrixPaused`).
//
// COMPILE ONLY from the implementer's session -- the controller runs it after
// rebuilding the images. Verify with
// `cd e2e && cargo test --no-run --test graceful_shutdown`.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`,
// like every suite in this directory.
mod support;

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use kubeclaw_broker::KeyRing;

use support::*;

/// Termination phase budgets, measured from the old pod's
/// `metadata.deletionTimestamp` appearing to the pod being gone. (Measuring
/// from the restart would also include the NEW pod becoming Ready, 6-9 s, and
/// be flaky by construction.) A missing SIGTERM handler shows ~30 s+ (the
/// full grace period, then SIGKILL).
const BROKER_TERMINATION_BUDGET: Duration = Duration::from_secs(8);
/// 5 s intentional gRPC session grace + margin.
const COORDINATOR_TERMINATION_BUDGET: Duration = Duration::from_secs(12);

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        adopt_or_bring_up().map(|(ring, _)| ring)
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

struct PodInfo {
    name: String,
    phase: String,
    deletion_timestamp: Option<String>,
}

/// Name, phase and deletionTimestamp (if set) of every pod matching
/// `selector`. Each call is bounded (`--request-timeout=5s`) so a hung
/// apiserver call fails loudly instead of stretching the gap between polls.
fn pods_info(selector: &str) -> Result<Vec<PodInfo>> {
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "--request-timeout=5s",
        "get",
        "pods",
        "-l",
        selector,
        "-o",
        r#"jsonpath={range .items[*]}{.metadata.name}{" "}{.status.phase}{" "}{.metadata.deletionTimestamp}{"\n"}{end}"#,
    ])?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some(PodInfo {
                name: it.next()?.to_string(),
                phase: it.next()?.to_string(),
                deletion_timestamp: it.next().map(str::to_string),
            })
        })
        .collect())
}

/// Restarts `deployment/<name>` and returns how long the pre-restart pod took
/// to terminate: from its `deletionTimestamp` first being observed to the pod
/// being gone. If the pod vanishes between two polls without the timestamp
/// ever being seen, the elapsed time since the last SUCCESSFUL poll is
/// reported -- an upper bound on the termination time, which the caller's
/// budget then judges (never a made-up fast value).
fn restart_and_time_old_pod_termination(name: &str, selector: &str) -> Result<Duration> {
    let old = pods_info(selector)?;
    if old.len() != 1 {
        bail!("expected exactly one {name} pod before the restart, found {} ", old.len());
    }
    let old_name = old[0].name.clone();
    if old[0].phase != "Running" || old[0].deletion_timestamp.is_some() {
        bail!(
            "the {name} pod {old_name} must be Running and not already terminating before the \
             restart (phase {}, deletionTimestamp {:?})",
            old[0].phase,
            old[0].deletion_timestamp
        );
    }
    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "restart",
        &format!("deployment/{name}"),
    ])?;
    let started = Instant::now();
    let hard_stop = started + Duration::from_secs(180);
    let mut deleting_since: Option<Instant> = None;
    let mut last_poll_ok = Instant::now();
    loop {
        let pods = pods_info(selector)
            .with_context(|| format!("polling the old {name} pod's termination"))?;
        let now = Instant::now();
        match pods.iter().find(|p| p.name == old_name) {
            None => {
                let terminated = match deleting_since {
                    Some(t) => now - t,
                    // Never saw the deletionTimestamp: bound by the gap since
                    // the last successful poll.
                    None => now - last_poll_ok,
                };
                // Print the measurement first so a cleanup failure below
                // cannot hide it.
                eprintln!("old {name} pod termination measured: {terminated:?}");
                // Leave the cluster stable for whatever test runs next.
                wait_for_rollout_stable(
                    name,
                    selector,
                    Duration::from_secs(120),
                    Duration::from_secs(60),
                )?;
                return Ok(terminated);
            }
            Some(p) if p.deletion_timestamp.is_some() => {
                deleting_since.get_or_insert(now);
            }
            Some(_) => {}
        }
        last_poll_ok = now;
        if now >= hard_stop {
            bail!("old {name} pod {old_name} still present after 180 s");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The broker drains in-flight HTTP exchanges for up to its 20 s `DRAIN_DEADLINE`, by design. channel-matrix keeps a 30 s
/// `/sync` long-poll to conduit open THROUGH the broker almost all the time, so with it running the old broker pod takes
/// 10-22 s to go (measured 2026-11-06/08; 2.1-2.4 s without it) and this test measured the long-poll, not SIGTERM handling.
/// While the guard lives channel-matrix is scaled to 0 (its pod gone, so no poll is in flight); dropping it restores the
/// replica count and, when the adapter was Ready before, waits for it again. Cluster files run one at a time (gate.sh), so
/// no other test sees the adapter missing.
struct MatrixPaused {
    replicas: Option<String>,
    was_ready: bool,
}

impl MatrixPaused {
    fn pause() -> Result<MatrixPaused> {
        let spec = kubectl(&[
            "-n",
            NAMESPACE,
            "get",
            "deployment",
            "channel-matrix",
            "--ignore-not-found",
            "-o",
            "jsonpath={.spec.replicas} {.status.readyReplicas}",
        ])?;
        let mut it = spec.split_whitespace();
        let replicas = it.next().filter(|r| *r != "0").map(str::to_string);
        let was_ready = it.next().is_some_and(|r| r != "0");
        if replicas.is_some() {
            kubectl(&["-n", NAMESPACE, "scale", "deployment/channel-matrix", "--replicas=0"])?;
            match kubectl(&["-n", NAMESPACE, "wait", "--for=delete", "pod", "-l", "app=channel-matrix", "--timeout=60s"]) {
                Ok(_) => {}
                // Already gone before the wait started.
                Err(e) if format!("{e:#}").contains("no matching resources") => {}
                Err(e) => return Err(e.context("waiting for the channel-matrix pod to go before restarting the broker")),
            }
        }
        Ok(MatrixPaused { replicas, was_ready })
    }
}

impl Drop for MatrixPaused {
    fn drop(&mut self) {
        let Some(replicas) = &self.replicas else { return };
        if let Err(e) = kubectl(&["-n", NAMESPACE, "scale", "deployment/channel-matrix", &format!("--replicas={replicas}")]) {
            eprintln!("WARNING: could not restore channel-matrix to {replicas} replicas: {e:#}");
            return;
        }
        if self.was_ready {
            if let Err(e) = kubectl(&["-n", NAMESPACE, "rollout", "status", "deployment/channel-matrix", "--timeout=180s"]) {
                eprintln!("WARNING: channel-matrix did not become Ready again after the broker restart: {e:#}");
            }
        }
    }
}

#[test]
fn restarting_the_broker_terminates_the_old_pod_promptly() -> Result<()> {
    let _ring = broker_and_coordinator();
    let _matrix = MatrixPaused::pause()?;
    let took = restart_and_time_old_pod_termination("broker", "app=broker")?;
    assert!(
        took <= BROKER_TERMINATION_BUDGET,
        "old broker pod took {took:?} from deletionTimestamp to gone (budget \
         {BROKER_TERMINATION_BUDGET:?}); SIGTERM is not being handled (a 30 s grace \
         period + SIGKILL would show ~30 s)"
    );
    Ok(())
}

#[test]
fn restarting_the_coordinator_terminates_the_old_pod_promptly() -> Result<()> {
    let _ring = broker_and_coordinator();
    let took = restart_and_time_old_pod_termination("coordinator", "app=coordinator")?;
    assert!(
        took <= COORDINATOR_TERMINATION_BUDGET,
        "old coordinator pod took {took:?} from deletionTimestamp to gone (budget \
         {COORDINATOR_TERMINATION_BUDGET:?}: 5 s gRPC session grace + margin); SIGTERM is not \
         being handled (a 30 s grace period + SIGKILL would show ~30 s)"
    );
    Ok(())
}
