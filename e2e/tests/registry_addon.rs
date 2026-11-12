// e2e/tests/registry_addon.rs
//
// Spike codification (spec A20, docs/specs/2026-09-25-v2-registry-authz.md
// / .superpowers/sdd/2026-09-25-v2-registry-authz/spike-registry-addon.md):
// proves the minikube registry addon's digest-pinned ref actually pulls
// and runs on THIS cluster, independent of the coordinator/turn path Task
// 17's definition-of-done suite exercises end to end. If this test fails,
// every later e2e task in this plan is blocked -- it is the addon-path
// regression to check first.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (Task 1 wired the
// addon enable + push into that script).
mod support;

use std::time::{Duration, Instant};

use anyhow::Result;
use support::*;

#[test]
fn the_registry_addon_digest_ref_pulls_and_runs_a_pod() -> Result<()> {
    let digest_ref = resolve_registry_digest_ref("e2e")?;

    let pod_name = format!("registry-addon-spike-{}", std::process::id());
    let pod_yaml = format!(
        "apiVersion: v1\n\
         kind: Pod\n\
         metadata:\n\
         \x20\x20name: {pod_name}\n\
         spec:\n\
         \x20\x20restartPolicy: Never\n\
         \x20\x20containers:\n\
         \x20\x20- name: probe\n\
         \x20\x20\x20\x20image: {digest_ref}\n\
         \x20\x20\x20\x20imagePullPolicy: Always\n"
    );
    kubectl_apply(&pod_yaml)?;

    // Bounded poll (60s), same pattern registry.rs's Job-appearance wait
    // already uses -- not a new unbounded wait.
    let deadline = Instant::now() + Duration::from_secs(60);
    let last_phase = loop {
        let phase = kubectl(&[
            "-n",
            NAMESPACE,
            "get",
            "pod",
            &pod_name,
            "-o",
            "jsonpath={.status.phase}",
        ])
        .unwrap_or_default();
        if phase == "Running"
            || phase == "Succeeded"
            || phase == "Failed"
            || Instant::now() >= deadline
        {
            break phase;
        }
        std::thread::sleep(Duration::from_millis(500));
    };

    let events = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "events",
        "--field-selector",
        &format!("involvedObject.name={pod_name}"),
        "-o",
        "jsonpath={.items[*].reason}",
    ])
    .unwrap_or_default();

    let _ = kubectl(&[
        "-n",
        NAMESPACE,
        "delete",
        "pod",
        &pod_name,
        "--ignore-not-found",
    ]);

    assert!(
        events.contains("Pulled"),
        "expected a 'Pulled' event for {digest_ref} (pod ended in phase {last_phase:?}); \
         events seen: {events:?}"
    );
    // The test name promises "pulls and runs" -- proving the pull alone
    // (the assert above) is not proof the container ever executed. The
    // authoritative "it ran" signal from Kubernetes is the kubelet's
    // `Started` event, not the terminal Pod phase: this probe container
    // has no capability token mounted (it is a bare pull-proof pod, not a
    // real tool invocation) and tool-http-get's own `main` exits 1 the
    // moment it can't read `/var/run/kubeclaw/token` -- the exact "exited
    // 1, which is expected with no stdin payload" behavior the spike
    // record already documented. That takes the Pod to `Failed`, at a
    // speed that raced this poll's own observations empirically (confirmed
    // by hand: `last_phase` came back `"Failed"`, `Running` never observed
    // even at a 500ms poll interval) -- so asserting `last_phase` is
    // `Running`/`Succeeded` would fail this exact, correct pull-and-run
    // outcome. `Started` has none of that timing race: it is a durable
    // event, not a point-in-time phase read, and it fires only once the
    // container's process has actually begun.
    assert!(
        events.contains("Started"),
        "expected a 'Started' event for {digest_ref} (pod ended in phase {last_phase:?}) -- \
         'Pulled' alone proves the image was fetched, not that the container ran; \
         events seen: {events:?}"
    );
    Ok(())
}

#[cfg(test)]
mod is_transient_pg_connect_error_tests {
    use crate::support::is_transient_pg_connect_error;

    // Pure, no cluster. Owned here for the same reason as the tag tests.
    #[test]
    fn retries_connection_refused_and_timeouts() {
        let refused = "Error: connecting to Postgres\n\nCaused by:\n    error communicating with database: Connection refused (os error 111)";
        let timeout = "Error: connecting to Postgres\n\nCaused by:\n    pool timed out while waiting for an open connection";
        assert!(is_transient_pg_connect_error(refused));
        assert!(is_transient_pg_connect_error(timeout));
    }

    #[test]
    fn does_not_retry_other_errors() {
        // Positive control above proves the probe can see a transient error.
        assert!(!is_transient_pg_connect_error(
            "error: unexpected argument '--bogus' found"
        ));
        assert!(!is_transient_pg_connect_error(
            "Error: duplicate key value violates unique constraint \"principal_username_key\""
        ));
        // A connect failure that is NOT a network one (bad password) fails fast.
        assert!(!is_transient_pg_connect_error(
            "Error: connecting to Postgres\n\nCaused by:\n    password authentication failed for user \"kubeclaw\""
        ));
        // Network-ish text outside the connect step is not this race.
        assert!(!is_transient_pg_connect_error("Error: tool call timed out"));
    }
}

#[cfg(test)]
mod validate_registry_tag_tests {
    use crate::support::validate_registry_tag;

    // No cluster required -- validate_registry_tag is pure. Guards against
    // a tag string reaching `resolve_registry_digest_ref`'s remote shell
    // command unescaped (fix-round-1 quality review finding). Lives in
    // this suite specifically -- the one that owns the helper -- so it
    // does not get compiled and run into every other e2e binary that
    // declares `mod support;`.
    #[test]
    fn rejects_a_tag_with_shell_metacharacters() {
        assert!(validate_registry_tag("e2e'; id").is_err());
    }

    #[test]
    fn accepts_a_plain_tag() {
        assert!(validate_registry_tag("e2e").is_ok());
    }
}

#[cfg(test)]
mod validate_registry_repo_tests {
    use crate::support::validate_registry_repo;

    #[test]
    fn rejects_a_repo_with_shell_metacharacters_or_slashes() {
        for bad in ["", "tool-http-get'; id", "a/b", "A", "x y", "../x"] {
            assert!(validate_registry_repo(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn accepts_the_two_reference_tool_repos() {
        assert!(validate_registry_repo("tool-http-get").is_ok());
        assert!(validate_registry_repo("tool-http-request").is_ok());
    }
}
