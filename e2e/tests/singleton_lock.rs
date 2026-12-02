// e2e/tests/singleton_lock.rs
//
// The coordinator singleton lock (docs/specs/2026-12-02-v2-runtime-safety.md sections 1 and 10, remediation R1): the coordinator takes a
// session-level Postgres advisory lock before it runs migrations, so a SECOND coordinator process waits instead of running beside the
// first. This test scales `deployment/coordinator` to 2 replicas (a `kubectl scale` is not a rollout, so the `Recreate` strategy does
// not apply: the new pod of the same ReplicaSet starts at once beside the running one) and asserts:
//   * the second pod stays NOT Ready (it binds no listener while it waits, so every probe fails) and logs the WARN
//     `another coordinator holds the singleton lock; waiting`;
//   * the first pod is untouched: same pod, same container (no restart), still Ready, and a chat turn through the Service (which only
//     routes to Ready endpoints, so to the first pod) completes with a normal reply;
//   * after scaling back to 1 exactly one pod is Ready and it is the first one (a ReplicaSet scale-down removes a not-Ready pod first).
// The cleanup always scales back to 1 and waits for one Ready pod, also when an assertion failed (a Drop guard).
//
// The waiting pod is NOT waited on until its startupProbe restarts it (about 300 s), and the exit codes 0 (SIGTERM while waiting) and 70
// (a running coordinator that lost the lock) are not asserted here: they are covered by `crates/coordinator/tests/singleton_lock.rs` and
// `singleton_serve.rs`. Loop death (the 503 `/healthz`) and the zombie-session case have NO e2e: neither can be provoked in a cluster test
// without a fault-injection hook; the unit and integration tests cover them and the real zombie case is not reproduced.
//
// If the second pod cannot be scheduled (a ResourceQuota or an anti-affinity rule in a customised cluster) the test fails with
// `HARNESS_BROKEN` naming the pod's phase and conditions instead of passing without having observed the lock.
//
// COMPILE ONLY from an implementer's session -- the coordinator session runs it. It needs a cluster whose coordinator image carries the
// singleton lock (a `cluster-refresh.sh` after building the images).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`, like every suite in this directory.
mod support;

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use support::*;

const USER: &str = "singleton-lock-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "singleton-lock-http";
/// The exact WARN text of `singleton::acquire` (`crates/coordinator/src/singleton.rs`).
const WAIT_WARN: &str = "another coordinator holds the singleton lock";

fn pods() -> Result<Vec<String>> {
    let out = kubectl(&[
        "-n",
        NAMESPACE,
        "--request-timeout=10s",
        "get",
        "pods",
        "-l",
        "app=coordinator",
        "--field-selector=status.phase!=Failed",
        "-o",
        "jsonpath={.items[*].metadata.name}",
    ])?;
    Ok(out.split_whitespace().map(str::to_string).collect())
}

fn pod_field(pod: &str, path: &str) -> Result<String> {
    Ok(kubectl(&[
        "-n",
        NAMESPACE,
        "--request-timeout=10s",
        "get",
        "pod",
        pod,
        "-o",
        &format!("jsonpath={path}"),
    ])?
    .trim()
    .to_string())
}

fn pod_ready(pod: &str) -> Result<bool> {
    Ok(pod_field(pod, "{.status.conditions[?(@.type==\"Ready\")].status}")? == "True")
}

fn pod_restarts(pod: &str) -> Result<String> {
    pod_field(
        pod,
        "{.status.containerStatuses[?(@.name==\"coordinator\")].restartCount}",
    )
}

fn pod_container_id(pod: &str) -> Result<String> {
    pod_field(
        pod,
        "{.status.containerStatuses[?(@.name==\"coordinator\")].containerID}",
    )
}

fn describe_pods() -> String {
    match pods() {
        Ok(names) => names
            .iter()
            .map(|p| {
                format!(
                    "{p}: phase {:?}, ready {:?}, restarts {:?}",
                    pod_field(p, "{.status.phase}"),
                    pod_ready(p),
                    pod_restarts(p)
                )
            })
            .collect::<Vec<_>>()
            .join("; "),
        Err(e) => format!("{e:#}"),
    }
}

/// Scales the Deployment back to one replica and waits for exactly one Ready pod.
fn scale_back_and_wait() -> Result<()> {
    kubectl(&[
        "-n",
        NAMESPACE,
        "scale",
        "deployment/coordinator",
        "--replicas=1",
    ])?;
    wait_until(
        "exactly one Ready coordinator pod after scaling back to 1",
        Duration::from_secs(180),
        Duration::from_secs(2),
        || {
            let names = pods()?;
            if names.len() != 1 {
                return Ok(None);
            }
            Ok(pod_ready(&names[0])?.then(|| names[0].clone()))
        },
        describe_pods,
    )?;
    Ok(())
}

/// Always restores one replica, also after a failed assertion, so whatever runs next finds a single working coordinator.
struct ScaleBack;
impl Drop for ScaleBack {
    fn drop(&mut self) {
        if let Err(e) = scale_back_and_wait() {
            eprintln!("singleton_lock cleanup: {e:#}");
        }
    }
}

#[test]
fn a_second_coordinator_pod_waits_for_the_lock_and_the_first_keeps_serving() -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    let credential = seed_e2e_fixture(CHANNEL, USER, &[], &[])?;
    let credential_file = write_temp_credential("singleton-lock", &credential);
    let binary = channel_http_binary()?;

    // The first coordinator: one Ready pod.
    let first = {
        let names = pods()?;
        if names.len() != 1 {
            bail!("expected exactly one coordinator pod before scaling, found {names:?}");
        }
        if !pod_ready(&names[0])? {
            bail!(
                "the coordinator pod {} is not Ready before the test",
                names[0]
            );
        }
        names[0].clone()
    };
    let first_container = pod_container_id(&first)?;
    let first_restarts = pod_restarts(&first)?;

    let _scale_back = ScaleBack;
    kubectl(&[
        "-n",
        NAMESPACE,
        "scale",
        "deployment/coordinator",
        "--replicas=2",
    ])?;

    // The second pod appears (the scale created it in the same ReplicaSet, beside the first).
    let second = wait_until(
        "a second coordinator pod appearing",
        Duration::from_secs(60),
        Duration::from_secs(1),
        || Ok(pods()?.into_iter().find(|p| *p != first)),
        describe_pods,
    )?;
    // Not scheduled (quota, anti-affinity) is a harness problem, not a lock result.
    let scheduled = wait_until(
        "the second coordinator pod being scheduled",
        Duration::from_secs(60),
        Duration::from_secs(1),
        || {
            Ok((pod_field(
                &second,
                "{.status.conditions[?(@.type==\"PodScheduled\")].status}",
            )? == "True")
                .then_some(()))
        },
        || {
            format!(
                "HARNESS_BROKEN: {second} was never scheduled: {:?}",
                pod_field(&second, "{.status.conditions[*].message}")
            )
        },
    );
    scheduled?;

    // It waits: the WARN is in its log. (`kubectl logs` fails while the container is still being created: not yet.)
    let log = wait_until(
        "the second pod logging that another coordinator holds the singleton lock",
        Duration::from_secs(150),
        Duration::from_secs(2),
        || {
            let out = kubectl(&["-n", NAMESPACE, "logs", &second, "-c", "coordinator"])
                .map(|l| strip_ansi_codes(&l))
                .unwrap_or_default();
            Ok(out.lines().any(|l| l.contains(WAIT_WARN)).then_some(out))
        },
        || {
            format!(
                "log: {:?}\npods: {}",
                kubectl(&[
                    "-n",
                    NAMESPACE,
                    "logs",
                    &second,
                    "-c",
                    "coordinator",
                    "--tail=20"
                ])
                .map(|l| strip_ansi_codes(&l)),
                describe_pods()
            )
        },
    )?;
    let warn_line = log
        .lines()
        .find(|l| l.contains(WAIT_WARN))
        .ok_or_else(|| anyhow!("the WARN line vanished"))?;
    assert!(
        warn_line.contains("WARN"),
        "the wait is logged at WARN: {warn_line}"
    );

    // ... and stays not Ready (it binds no listener while it waits): checked now and again after a pause.
    assert!(
        !pod_ready(&second)?,
        "the waiting coordinator pod {second} must not be Ready: {}",
        describe_pods()
    );
    std::thread::sleep(Duration::from_secs(15));
    assert!(
        !pod_ready(&second)?,
        "the waiting coordinator pod {second} must still not be Ready: {}",
        describe_pods()
    );

    // The first pod is untouched: same container, no restart, Ready, and it serves a chat turn through the Service (which only routes
    // to Ready endpoints, that is to the first pod).
    assert!(pod_ready(&first)?, "the first pod {first} stays Ready");
    assert_eq!(
        pod_restarts(&first)?,
        first_restarts,
        "the first pod was not restarted"
    );
    assert_eq!(
        pod_container_id(&first)?,
        first_container,
        "the first pod kept its container"
    );
    {
        let pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(
            &binary,
            &format!("http://127.0.0.1:{}", pf.local_port),
            CHANNEL,
            &credential_file,
        )?;
        let reply = adapter.say(
            NATIVE_USER,
            &unique("conv-singleton"),
            "hello with a second coordinator waiting",
            &unique("k-singleton"),
        )?;
        assert!(
            !reply.is_empty() && !reply.contains("turn_error"),
            "the first coordinator keeps serving: {reply}"
        );
    }

    // Scale back: one Ready pod, and it is the first one (a not-Ready pod goes first on scale-down).
    scale_back_and_wait()?;
    let names = pods()?;
    assert_eq!(
        names,
        vec![first.clone()],
        "the surviving pod is the first one"
    );
    assert_eq!(
        pod_restarts(&first)?,
        first_restarts,
        "the first pod was never restarted"
    );
    Ok(())
}
