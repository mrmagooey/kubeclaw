//! Keyring adoption against the live cluster (docs/specs/2026-10-27-v2-test-speed.md D7): a second adopt-or-bring-up leaves the
//! broker and coordinator pods alone, and a removed marker forces a real bring-up that re-establishes it. The Secret's data is never read
//! into an output or an assertion message; only pod UIDs and the marker's presence are compared.
use anyhow::Result;
use support::{adopt_or_bring_up, ensure_control_plane, kubectl, BringUpReason, KeyringDecision, KEYRING_MARKER, NAMESPACE};

mod support;

fn pod_uids() -> Result<String> {
    let mut all = Vec::new();
    for app in ["broker", "coordinator"] {
        let uids = kubectl(&["-n", NAMESPACE, "get", "pods", "-l", &format!("app={app}"), "-o", "jsonpath={.items[*].metadata.uid}"])?;
        all.push(format!("{app}:{}", uids.trim()));
    }
    Ok(all.join(" "))
}

fn secret_marker() -> Result<String> {
    let path = format!("jsonpath={{.metadata.annotations.{}}}", KEYRING_MARKER.replace('.', "\\."));
    Ok(kubectl(&["-n", NAMESPACE, "get", "secret", "broker-signing-key", "-o", &path])?.trim().to_string())
}

#[test]
fn a_second_adopt_or_bring_up_adopts_and_leaves_both_pods_alone() -> Result<()> {
    ensure_control_plane()?;
    adopt_or_bring_up()?; // whatever the state was, it is consistent afterwards
    let before = pod_uids()?;
    let (_ring, decision) = adopt_or_bring_up()?;
    assert_eq!(decision, KeyringDecision::Adopt, "the cluster was just made consistent");
    assert_eq!(pod_uids()?, before, "adopting must not restart the broker or the coordinator");
    assert!(!secret_marker()?.is_empty());
    Ok(())
}

#[test]
fn a_removed_marker_forces_a_full_bring_up_that_restores_it() -> Result<()> {
    ensure_control_plane()?;
    adopt_or_bring_up()?;
    let before = pod_uids()?;
    kubectl(&["-n", NAMESPACE, "annotate", "secret", "broker-signing-key", &format!("{KEYRING_MARKER}-")])?;
    assert!(secret_marker()?.is_empty(), "the marker must be gone before the call under test");
    let (_ring, decision) = adopt_or_bring_up()?;
    assert_eq!(decision, KeyringDecision::BringUp(BringUpReason::NoMarker));
    assert_ne!(pod_uids()?, before, "a bring-up replaces the pods");
    assert!(!secret_marker()?.is_empty(), "the marker is re-established");
    let (_ring, again) = adopt_or_bring_up()?;
    assert_eq!(again, KeyringDecision::Adopt, "and the very next call adopts it");
    Ok(())
}
